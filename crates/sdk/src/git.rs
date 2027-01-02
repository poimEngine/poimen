//! Git through the daemon, with pages already joined. Keep one client
//! for a whole read: the daemon ties each snapshot to its connection.
use crate::{ControlClient, ControlError, control::Uuid};
pub use poimen_protocol::v2::git::{
    COMMIT_ENV, GitCommitPhase, GitCommitState, GitDiff, GitEntry, GitPath, GitSection, GitStatus,
    GitWorktree, MAX_DIFF_BYTES,
};
use poimen_protocol::v2::{Operation, Reply};
use std::time::Instant;

/// The full text of a diff, or the content of an untracked file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    pub binary: bool,
    pub truncated: bool,
    pub bytes: Vec<u8>,
}

/// `root` is an absolute directory. A managed agent passes `None`.
pub fn open(
    client: &mut ControlClient,
    workspace: &str,
    root: Option<GitPath>,
    deadline: Instant,
) -> Result<Vec<GitWorktree>, ControlError> {
    let operation = Operation::GitOpen {
        workspace: workspace.into(),
        root,
    };
    match client.call_until(operation, deadline)? {
        Reply::GitWorktrees { worktrees } => Ok(worktrees),
        _ => Err(ControlError::InvalidReply),
    }
}

pub fn status(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    deadline: Instant,
) -> Result<GitStatus, ControlError> {
    status_since(client, workspace, worktree, None, deadline)
}

pub fn status_since(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    base_rev: Option<&str>,
    deadline: Instant,
) -> Result<GitStatus, ControlError> {
    let mut whole: Option<GitStatus> = None;
    let mut page = None;
    loop {
        let operation = Operation::GitStatus {
            workspace: workspace.into(),
            worktree,
            base_rev: base_rev.map(str::to_owned),
            page,
        };
        let Reply::GitStatus { status } = client.call_until(operation, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        page = status.next;
        // A page that adds nothing would never end.
        if page.is_some() && status.entries.is_empty() {
            return Err(ControlError::InvalidReply);
        }
        match &mut whole {
            Some(first) => first.entries.extend(status.entries),
            None => whole = Some(status),
        }
        if page.is_none() {
            let mut status = whole.ok_or(ControlError::InvalidReply)?;
            status.next = None;
            return Ok(status);
        }
    }
}

pub fn diff(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    entry: &GitEntry,
    max_bytes: u32,
    deadline: Instant,
) -> Result<Diff, ControlError> {
    diff_since(
        client, workspace, worktree, entry, None, max_bytes, deadline,
    )
}

pub fn diff_since(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    entry: &GitEntry,
    base_rev: Option<&str>,
    max_bytes: u32,
    deadline: Instant,
) -> Result<Diff, ControlError> {
    let mut bytes = Vec::new();
    let mut page = None;
    loop {
        let operation = Operation::GitDiff {
            workspace: workspace.into(),
            worktree,
            path: entry.path.clone(),
            renamed_from: entry.renamed_from.clone(),
            section: entry.section,
            base_rev: base_rev.map(str::to_owned),
            max_bytes,
            page,
        };
        let Reply::GitDiff { diff } = client.call_until(operation, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        let part = diff.bytes().ok_or(ControlError::InvalidReply)?;
        page = diff.next;
        if page.is_some() && part.is_empty() {
            return Err(ControlError::InvalidReply);
        }
        bytes.extend(part);
        if page.is_none() {
            return Ok(Diff {
                binary: diff.binary,
                truncated: diff.truncated,
                bytes,
            });
        }
    }
}

/// Stage or unstage one entry. `version` comes from the status that showed it.
/// Returns the new version. `conflict` means someone else changed the index.
pub fn change(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    version: &str,
    entry: &GitEntry,
    stage: bool,
    deadline: Instant,
) -> Result<String, ControlError> {
    let (workspace, version) = (workspace.into(), version.into());
    let (path, renamed_from) = (entry.path.clone(), entry.renamed_from.clone());
    let operation = if stage {
        Operation::GitStage {
            workspace,
            worktree,
            version,
            path,
            renamed_from,
        }
    } else {
        Operation::GitUnstage {
            workspace,
            worktree,
            version,
            path,
            renamed_from,
        }
    };
    match client.call_until(operation, deadline)? {
        Reply::GitChanged { version, .. } => Ok(version),
        _ => Err(ControlError::InvalidReply),
    }
}

/// This process's values for the variables a commit accepts.
pub fn commit_env() -> std::collections::BTreeMap<String, String> {
    COMMIT_ENV
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect()
}

/// Send `git_commit`, `git_commit_status` or `git_commit_cancel`.
pub fn commit(
    client: &mut ControlClient,
    operation: Operation,
    deadline: Instant,
) -> Result<GitCommitState, ControlError> {
    match client.call_until(operation, deadline)? {
        Reply::GitCommit { commit } => Ok(commit),
        _ => Err(ControlError::InvalidReply),
    }
}
