//! Git-only Changes & Diff inspection grouped by repository and worktree (aligned with `poimen-context` `06.1`).

use poimen_sdk::git::{Diff, GitCommitPhase, GitEntry, GitPath, GitSection, MAX_DIFF_BYTES};
use poimen_sdk::{
    ControlClient, ControlError,
    control::{Operation, Uuid},
    git::{change, commit, commit_env, diff_since, open, status_since},
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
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

/// UI state of the interactive Git Changes & Diff overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangesView {
    /// When true, `j`/`k` and arrows scroll the `Unified Diff` pane instead of the file list.
    pub diff_focused: bool,
    /// Top line index displayed inside the `Unified Diff` pane.
    pub diff_scroll: usize,
    /// A background worktree status query is currently running.
    pub loading: bool,
    /// A background file diff query is currently running.
    pub diff_loading: bool,
    /// When set, the view is comparing worktree files against `base_rev` (read-only).
    pub base_rev: Option<String>,
}

/// Find the next `@@` hunk header line strictly after `current`, or `None` if none remains.
pub fn next_hunk_line(lines: &[String], current: usize) -> Option<usize> {
    let start = current.saturating_add(1);
    lines
        .iter()
        .enumerate()
        .skip(start)
        .find_map(|(i, line)| line.starts_with("@@").then_some(i))
}

/// Find the previous `@@` hunk header line strictly before `current`, or `None` if none precedes it.
pub fn prev_hunk_line(lines: &[String], current: usize) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .take(current)
        .rev()
        .find_map(|(i, line)| line.starts_with("@@").then_some(i))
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
    /// Present when this item comes from a comparison against a base revision (e.g. `:fanout`).
    pub base_rev: Option<String>,
}

/// One worktree group with its inline repository + branch header (`06.1` PR #9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChangesGroup {
    pub worktree: Uuid,
    /// HEAD and index as shown. A change against any other version is refused.
    pub version: String,
    pub repo_name: String,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub detached_head: bool,
    pub items: Vec<GitChangeItem>,
    pub truncated: bool,
    /// Base revision this group was compared against, if any.
    pub base_rev: Option<String>,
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
        ControlError::Rejected { code, .. } if code == "conflict" => {
            "the index changed outside this view: review the list and repeat".into()
        }
        ControlError::Rejected { code, message } if code == "git_failed" => message,
        other => other.to_string(),
    }
}

/// Ask the daemon for the worktrees around `cwd` and the changes in each one.
pub fn collect_worktree_changes(
    socket: &Path,
    workspace: &str,
    cwd: &Path,
) -> Result<Vec<WorktreeChangesGroup>, String> {
    collect_worktree_changes_since(socket, workspace, cwd, None)
}

/// Ask the daemon for worktrees around `cwd`, optionally comparing against `base_rev`.
/// When `base_rev` is `Some`, only the worktree containing `cwd` is compared against it so
/// other worktrees in the repository do not fail or pollute a `:fanout` attempt diff.
pub fn collect_worktree_changes_since(
    socket: &Path,
    workspace: &str,
    cwd: &Path,
    base_rev: Option<&str>,
) -> Result<Vec<WorktreeChangesGroup>, String> {
    let until = Instant::now() + PATIENCE;
    let base_owned = base_rev.map(str::to_owned);
    let read = || {
        let mut client = ControlClient::connect_until(socket, until)?;
        let root = GitPath::new(cwd.as_os_str().as_bytes());
        let mut trees = open(&mut client, workspace, Some(root), until)?;
        if base_rev.is_some() {
            let target = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            let mut matched = Vec::new();
            for tree in &trees {
                if let Ok(path) = os_string(&tree.path) {
                    let wt = PathBuf::from(path);
                    let wt_canon = std::fs::canonicalize(&wt).unwrap_or(wt);
                    if target == wt_canon || target.starts_with(&wt_canon) {
                        matched.push(tree.clone());
                    }
                }
            }
            if !matched.is_empty() {
                // Keep the deepest matching worktree (exact match for a linked worktree).
                matched
                    .sort_by_key(|t| std::cmp::Reverse(os_string(&t.path).map_or(0, |s| s.len())));
                matched.truncate(1);
                trees = matched;
            }
        }
        let mut groups = Vec::new();
        for tree in trees {
            let found = match status_since(&mut client, workspace, tree.worktree, base_rev, until) {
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
                        base_rev: base_owned.clone(),
                    })
                })
                .collect::<Result<_, ControlError>>()?;
            groups.push(WorktreeChangesGroup {
                worktree: tree.worktree,
                version: found.version,
                repo_name: tree.repository,
                worktree_path,
                branch: found.branch,
                detached_head: found.detached,
                items,
                truncated: found.truncated,
                base_rev: base_owned.clone(),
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

    fn entry(&self) -> GitEntry {
        GitEntry {
            path: GitPath::new(self.path.as_bytes()),
            renamed_from: self
                .renamed_from
                .as_ref()
                .map(|p| GitPath::new(p.as_bytes())),
            section: self.section.into(),
            letter: self.status_letter,
            binary: self.binary,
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

/// Only preview a bounded prefix. The daemon checks the path again on every read.
pub fn load_file_diff(socket: &Path, workspace: &str, item: &GitChangeItem) -> Vec<String> {
    let label = item.display_path();
    let binary = || vec![format!("Binary file {label} (no text diff)")];
    if item.binary {
        return binary();
    }
    let untracked = item.section == ChangeSection::Untracked;
    let until = Instant::now() + PATIENCE;
    let read = ControlClient::connect_until(socket, until).and_then(|mut client| {
        diff_since(
            &mut client,
            workspace,
            item.worktree,
            &item.entry(),
            item.base_rev.as_deref(),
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
    for line in text.lines() {
        let line = printable(line);
        out.push(if untracked { format!("+{line}") } else { line });
    }
    if truncated {
        // Put the notice at the top so it is visible even in a short pane.
        out.insert(0, "[preview truncated]".into());
    }
    if out.is_empty() {
        out.push(format!("(no textual diff for {label})"));
    }
    out
}

/// Stage or unstage what the view shows. The working copy is left intact.
pub fn change_file(
    socket: &Path,
    workspace: &str,
    groups: &[WorktreeChangesGroup],
    item: &GitChangeItem,
    stage: bool,
) -> Result<(), String> {
    let until = Instant::now() + PATIENCE;
    let version = groups
        .iter()
        .find(|g| g.worktree == item.worktree)
        .map_or("", |g| g.version.as_str());
    ControlClient::connect_until(socket, until)
        .and_then(|mut client| {
            change(
                &mut client,
                workspace,
                item.worktree,
                version,
                &item.entry(),
                stage,
                until,
            )
        })
        .map(|_| ())
        .map_err(explain)
}

/// Commit what is staged and wait for the hooks. Run it outside the UI loop.
pub fn commit_worktree(
    socket: &Path,
    workspace: &str,
    group: &WorktreeChangesGroup,
    message: &str,
) -> Result<String, String> {
    if message.trim().is_empty() {
        return Err("commit message must not be empty".to_string());
    }
    let request_id = Uuid::now_v7();
    let mut operation = Operation::GitCommit {
        workspace: workspace.into(),
        worktree: group.worktree,
        version: group.version.clone(),
        request_id,
        message: message.into(),
        env: commit_env(),
    };
    let mut started = false;
    let end = loop {
        let until = Instant::now() + PATIENCE;
        let state = ControlClient::connect_until(socket, until)
            .and_then(|mut client| commit(&mut client, operation, until));
        match state {
            Ok(state) if state.phase == GitCommitPhase::Running => started = true,
            Ok(state) => break state,
            // Git keeps going without us. Do not call that a failure.
            Err(e @ (ControlError::Transport(_) | ControlError::DeadlineExpired)) => {
                return Err(format!("outcome unknown, check git log: {}", explain(e)));
            }
            Err(e) if started => {
                return Err(format!("outcome unknown, check git log: {}", explain(e)));
            }
            Err(e) => return Err(explain(e)),
        }
        operation = Operation::GitCommitStatus {
            workspace: workspace.into(),
            request_id,
            wait_ms: 10_000,
        };
    };
    let said = end.output.unwrap_or_default();
    match end.phase {
        // Git's own summary comes after whatever the hooks wrote.
        GitCommitPhase::Committed => Ok(said
            .lines()
            .rfind(|l| l.starts_with('[') && l.contains("] "))
            .map(str::to_owned)
            .or(end.commit)
            .unwrap_or_else(|| "committed".into())),
        GitCommitPhase::Unknown => Err("outcome unknown, check git log".into()),
        _ if said.is_empty() => Err("Git gave no reason".into()),
        _ => Err(said),
    }
}

type DiffCacheKey = (Uuid, String, OsString, ChangeSection, Option<String>);

/// Result delivered by a background Git worker thread to the UI loop.
#[derive(Debug)]
pub enum ChangesUpdate {
    List {
        generation: u64,
        worktree_focus: Option<PathBuf>,
        base_rev: Option<String>,
        reset_selection: bool,
        result: Result<Vec<WorktreeChangesGroup>, String>,
    },
    Diff {
        generation: u64,
        cache_key: DiffCacheKey,
        lines: Vec<String>,
    },
    Mutated {
        generation: u64,
        list_generation: u64,
        message: String,
        list_result: Result<Vec<WorktreeChangesGroup>, String>,
    },
}

/// Parameters for an asynchronous worktree status refresh.
#[derive(Debug, Clone)]
pub struct ChangesRequest {
    pub socket: PathBuf,
    pub workspace: String,
    pub cwd: PathBuf,
    pub base_rev: Option<String>,
    pub worktree_focus: Option<PathBuf>,
    pub reset_selection: bool,
}

/// Non-blocking coordinator for Git status, diff and stage/unstage requests.
/// Every new request advances its generation counter so slow, stale replies are discarded.
pub struct ChangesLoader {
    tx: Sender<ChangesUpdate>,
    rx: Receiver<ChangesUpdate>,
    list_gen: u64,
    diff_gen: u64,
    mutate_gen: u64,
    last_cwd: PathBuf,
    last_base_rev: Option<String>,
    diff_cache: BTreeMap<DiffCacheKey, Vec<String>>,
    wakeup: Option<crate::event_loop::WakeupSender>,
}

impl Default for ChangesLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl ChangesLoader {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            list_gen: 0,
            diff_gen: 0,
            mutate_gen: 0,
            last_cwd: PathBuf::from("."),
            last_base_rev: None,
            diff_cache: BTreeMap::new(),
            wakeup: None,
        }
    }

    pub fn set_wakeup(&mut self, wakeup: crate::event_loop::WakeupSender) {
        self.wakeup = Some(wakeup);
    }

    pub fn last_cwd(&self) -> &Path {
        &self.last_cwd
    }

    pub fn last_base_rev(&self) -> Option<&str> {
        self.last_base_rev.as_deref()
    }

    pub fn cancel_all(&mut self) {
        self.list_gen = self.list_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
    }

    pub fn request_list(&mut self, req: ChangesRequest, view: &mut ChangesView) {
        let ChangesRequest {
            socket,
            workspace,
            cwd,
            base_rev,
            worktree_focus,
            reset_selection,
        } = req;
        self.list_gen = self.list_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.last_cwd = cwd.clone();
        self.last_base_rev = base_rev.clone();
        view.loading = true;
        view.diff_loading = false;
        view.base_rev = base_rev.clone();
        if reset_selection {
            view.diff_scroll = 0;
            view.diff_focused = false;
        }
        let generation = self.list_gen;
        let tx = self.tx.clone();
        let wakeup = self.wakeup.clone();
        thread::spawn(move || {
            let result =
                collect_worktree_changes_since(&socket, &workspace, &cwd, base_rev.as_deref());
            let _ = tx.send(ChangesUpdate::List {
                generation,
                worktree_focus,
                base_rev,
                reset_selection,
                result,
            });
            if let Some(w) = wakeup {
                w.wake();
            }
        });
    }

    pub fn request_diff(
        &mut self,
        socket: PathBuf,
        workspace: String,
        groups: &[WorktreeChangesGroup],
        item: &GitChangeItem,
        view: &mut ChangesView,
        selected_diff_lines: &mut Vec<String>,
    ) {
        self.diff_gen = self.diff_gen.wrapping_add(1);
        view.diff_scroll = 0;
        let version = groups
            .iter()
            .find(|g| g.worktree == item.worktree)
            .map(|g| g.version.clone())
            .unwrap_or_default();
        let cache_key: DiffCacheKey = (
            item.worktree,
            version,
            item.path.clone(),
            item.section,
            item.base_rev.clone(),
        );
        if let Some(cached) = self.diff_cache.get(&cache_key) {
            *selected_diff_lines = cached.clone();
            view.diff_loading = false;
            return;
        }
        view.diff_loading = true;
        selected_diff_lines.clear();
        let generation = self.diff_gen;
        let item = item.clone();
        let tx = self.tx.clone();
        let wakeup = self.wakeup.clone();
        thread::spawn(move || {
            let lines = load_file_diff(&socket, &workspace, &item);
            let _ = tx.send(ChangesUpdate::Diff {
                generation,
                cache_key,
                lines,
            });
            if let Some(w) = wakeup {
                w.wake();
            }
        });
    }

    pub fn request_change(
        &mut self,
        socket: PathBuf,
        workspace: String,
        groups: Vec<WorktreeChangesGroup>,
        item: GitChangeItem,
        stage: bool,
    ) {
        self.mutate_gen = self.mutate_gen.wrapping_add(1);
        self.list_gen = self.list_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        let generation = self.mutate_gen;
        let list_generation = self.list_gen;
        let cwd = self.last_cwd.clone();
        let label = item.display_path();
        let tx = self.tx.clone();
        let wakeup = self.wakeup.clone();
        thread::spawn(move || {
            let done = change_file(&socket, &workspace, &groups, &item, stage);
            let message = match done {
                Ok(()) if stage => format!("staged {label}"),
                Ok(()) => format!("unstaged {label}"),
                Err(e) => e,
            };
            // Refresh the list atomically in the same worker so the updated index version
            // lands on screen together with the status message (no stale-version window).
            let list_result = collect_worktree_changes(&socket, &workspace, &cwd);
            let _ = tx.send(ChangesUpdate::Mutated {
                generation,
                list_generation,
                message,
                list_result,
            });
            if let Some(w) = wakeup {
                w.wake();
            }
        });
    }

    pub fn try_recv(&self) -> Option<ChangesUpdate> {
        self.rx.try_recv().ok()
    }

    /// Apply one update if its generation is still current.
    /// Returns `(changed, needs_diff_refresh, needs_list_refresh, optional_status_message)`.
    pub fn apply_update(
        &mut self,
        update: ChangesUpdate,
        change_groups: &mut Vec<WorktreeChangesGroup>,
        selected_diff_lines: &mut Vec<String>,
        overlay_selected: &mut usize,
        view: &mut ChangesView,
    ) -> (bool, bool, bool, Option<String>) {
        match update {
            ChangesUpdate::List {
                generation,
                worktree_focus,
                base_rev,
                reset_selection,
                result,
            } => {
                if generation != self.list_gen {
                    return (false, false, false, None);
                }
                view.loading = false;
                view.base_rev = base_rev;
                let mut status_msg = None;
                match result {
                    Ok(groups) => {
                        *change_groups = groups;
                        let flat = flatten_change_items(change_groups);
                        let total = flat.len();
                        if let Some(target_wt) = worktree_focus {
                            let target_canon = std::fs::canonicalize(&target_wt)
                                .unwrap_or_else(|_| target_wt.clone());
                            if let Some(at) = flat.iter().position(|i| {
                                i.worktree_path == target_wt
                                    || std::fs::canonicalize(&i.worktree_path)
                                        .is_ok_and(|p| p == target_canon)
                            }) {
                                *overlay_selected = at;
                            } else {
                                *overlay_selected = 0;
                                status_msg = Some(if view.base_rev.is_some() {
                                    format!("no changes from base in {}", target_wt.display())
                                } else {
                                    format!("no uncommitted changes in {}", target_wt.display())
                                });
                            }
                        } else if reset_selection || total == 0 {
                            *overlay_selected = 0;
                        } else if *overlay_selected >= total {
                            *overlay_selected = total - 1;
                        }
                        if total == 0 {
                            selected_diff_lines.clear();
                            view.diff_loading = false;
                            view.diff_scroll = 0;
                            return (true, false, false, status_msg);
                        }
                        (true, true, false, status_msg)
                    }
                    Err(error) => {
                        change_groups.clear();
                        *overlay_selected = 0;
                        *selected_diff_lines = vec![error];
                        view.diff_loading = false;
                        view.diff_scroll = 0;
                        (true, false, false, None)
                    }
                }
            }
            ChangesUpdate::Diff {
                generation,
                cache_key,
                lines,
            } => {
                if generation != self.diff_gen {
                    return (false, false, false, None);
                }
                if self.diff_cache.len() >= 64 {
                    self.diff_cache.clear();
                }
                self.diff_cache.insert(cache_key, lines.clone());
                *selected_diff_lines = lines;
                view.diff_loading = false;
                view.diff_scroll = 0;
                (true, false, false, None)
            }
            ChangesUpdate::Mutated {
                generation,
                list_generation,
                message,
                list_result,
            } => {
                if generation != self.mutate_gen {
                    return (false, false, false, None);
                }
                self.diff_cache.clear();
                if list_generation != self.list_gen {
                    return (true, false, false, Some(message));
                }
                view.loading = false;
                match list_result {
                    Ok(groups) => {
                        *change_groups = groups;
                        let total = flatten_change_items(change_groups).len();
                        if total == 0 {
                            *overlay_selected = 0;
                            selected_diff_lines.clear();
                            view.diff_loading = false;
                            view.diff_scroll = 0;
                            return (true, false, false, Some(message));
                        }
                        if *overlay_selected >= total {
                            *overlay_selected = total - 1;
                        }
                        (true, true, false, Some(message))
                    }
                    Err(error) => {
                        change_groups.clear();
                        *overlay_selected = 0;
                        *selected_diff_lines = vec![error];
                        view.diff_loading = false;
                        view.diff_scroll = 0;
                        (true, false, false, Some(message))
                    }
                }
            }
        }
    }
}
