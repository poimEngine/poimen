//! Git-only Changes & Diff inspection grouped by repository and worktree (aligned with `poimen-context` `06.1`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    pub path: String,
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
        if !wt.is_dir() {
            continue;
        }
        if let Some(group) = collect_one_worktree(&repo_name, &wt) {
            groups.push(group);
        }
    }
    groups
}

fn discover_worktrees(cwd: &Path) -> Vec<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["worktree", "list", "--porcelain"])
        .output();
    if let Ok(out) = out
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let paths: Vec<PathBuf> = text
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(|p| PathBuf::from(p.trim()))
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    let top = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    if let Ok(out) = top
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() {
            return vec![PathBuf::from(p)];
        }
    }
    Vec::new()
}

fn collect_one_worktree(repo_name: &str, wt_path: &Path) -> Option<WorktreeChangesGroup> {
    let out = Command::new("git")
        .arg("-C")
        .arg(wt_path)
        .args(["status", "--porcelain=v1", "-b"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut branch = "HEAD".to_string();
    let mut detached_head = false;
    let mut items = Vec::new();

    for line in text.lines() {
        if let Some(hdr) = line.strip_prefix("## ") {
            let clean = hdr.split("...").next().unwrap_or(hdr).trim();
            if clean.starts_with("HEAD (no branch)") {
                branch = "HEAD (detached)".to_string();
                detached_head = true;
            } else if let Some(b) = clean.strip_prefix("No commits yet on ") {
                branch = b.trim().to_string();
            } else {
                branch = clean.to_string();
            }
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let raw_path = line[3..].trim();
        // Handle rename syntax `old -> new`.
        let path = raw_path
            .rsplit_once(" -> ")
            .map(|(_, new_p)| new_p)
            .unwrap_or(raw_path)
            .trim_matches('"')
            .to_string();

        let is_conflict = matches!((x, y), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D'));
        if is_conflict {
            items.push(GitChangeItem {
                worktree_path: wt_path.to_path_buf(),
                repo_name: repo_name.to_string(),
                branch: branch.clone(),
                path,
                status_letter: '!',
                section: ChangeSection::Conflicts,
                binary: false,
            });
            continue;
        }
        if x == '?' && y == '?' {
            let full = wt_path.join(&path);
            let binary = looks_binary_file(&full);
            items.push(GitChangeItem {
                worktree_path: wt_path.to_path_buf(),
                repo_name: repo_name.to_string(),
                branch: branch.clone(),
                path,
                status_letter: 'U',
                section: ChangeSection::Untracked,
                binary,
            });
            continue;
        }
        if x != ' ' {
            items.push(GitChangeItem {
                worktree_path: wt_path.to_path_buf(),
                repo_name: repo_name.to_string(),
                branch: branch.clone(),
                path: path.clone(),
                status_letter: x,
                section: ChangeSection::Staged,
                binary: false,
            });
        }
        if y != ' ' {
            items.push(GitChangeItem {
                worktree_path: wt_path.to_path_buf(),
                repo_name: repo_name.to_string(),
                branch: branch.clone(),
                path,
                status_letter: y,
                section: ChangeSection::Unstaged,
                binary: false,
            });
        }
    }

    items.sort_by(|a, b| a.section.cmp(&b.section).then_with(|| a.path.cmp(&b.path)));
    Some(WorktreeChangesGroup {
        repo_name: repo_name.to_string(),
        worktree_path: wt_path.to_path_buf(),
        branch,
        detached_head,
        items,
    })
}

fn looks_binary_file(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let sample = &bytes[..bytes.len().min(4096)];
    sample.contains(&0)
}

/// Load a unified diff (capped to 200 lines) for `item`, honoring `06.1` binary handling.
pub fn load_file_diff(item: &GitChangeItem) -> Vec<String> {
    if item.binary {
        return vec![format!("Binary file {} (no text diff)", item.path)];
    }
    if item.section == ChangeSection::Untracked {
        let full = item.worktree_path.join(&item.path);
        if looks_binary_file(&full) {
            return vec![format!("Binary file {} (no text diff)", item.path)];
        }
        return match fs::read_to_string(&full) {
            Ok(content) => {
                let mut out = vec![format!("+++ b/{} (untracked)", item.path)];
                for line in content.lines().take(180) {
                    out.push(format!("+{line}"));
                }
                out
            }
            Err(e) => vec![format!("(cannot read {}: {e})", item.path)],
        };
    }

    let mut args = vec!["diff", "--no-color"];
    if item.section == ChangeSection::Staged {
        args.push("--cached");
    }
    args.push("--");
    args.push(&item.path);

    match Command::new("git")
        .arg("-C")
        .arg(&item.worktree_path)
        .args(&args)
        .output()
    {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("Binary files ") && text.contains(" differ") {
                return vec![format!("Binary file {} (no text diff)", item.path)];
            }
            let lines: Vec<String> = text.lines().take(200).map(str::to_owned).collect();
            if lines.is_empty() {
                vec![format!("(no textual diff for {})", item.path)]
            } else {
                lines
            }
        }
        Ok(out) => vec![format!(
            "git diff error: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )],
        Err(e) => vec![format!("git diff error: {e}")],
    }
}

/// Stage `item` inside its worktree (`git add -- <path>`).
pub fn stage_file(item: &GitChangeItem) -> Result<(), String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(&item.worktree_path)
        .args(["add", "--", &item.path])
        .output()
        .map_err(|e| format!("git add failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Unstage `item` inside its worktree (`git reset HEAD -- <path>`).
pub fn unstage_file(item: &GitChangeItem) -> Result<(), String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(&item.worktree_path)
        .args(["reset", "HEAD", "--", &item.path])
        .output()
        .map_err(|e| format!("git reset failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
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
