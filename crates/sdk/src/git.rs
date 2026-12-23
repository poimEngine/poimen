//! Git reads through the daemon, with pages already joined. Keep one client
//! for a whole read: the daemon ties each snapshot to its connection.
use crate::{ControlClient, ControlError, control::Uuid};
pub use poimen_protocol::v2::git::{
    GitDiff, GitEntry, GitPath, GitSection, GitStatus, GitWorktree, MAX_DIFF_BYTES,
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
    let mut whole: Option<GitStatus> = None;
    let mut page = None;
    loop {
        let operation = Operation::GitStatus {
            workspace: workspace.into(),
            worktree,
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
    let mut bytes = Vec::new();
    let mut page = None;
    loop {
        let operation = Operation::GitDiff {
            workspace: workspace.into(),
            worktree,
            path: entry.path.clone(),
            renamed_from: entry.renamed_from.clone(),
            section: entry.section,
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
