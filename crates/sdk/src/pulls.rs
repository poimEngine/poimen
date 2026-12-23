//! Pull requests through the daemon. Worktree IDs come from `git::open`.
use crate::{ControlClient, ControlError, control::Uuid};
pub use poimen_protocol::v2::pulls::{
    MAX_PULL_DESCRIPTION, MAX_PULL_TITLE, PULL_ENV, PullCommit, PullDraft, RepoLink, RepoLinkKind,
    RepoProvider,
};
use poimen_protocol::v2::{Operation, Reply};
use std::time::Instant;

/// This process's values for the variables `gh` may need.
pub fn pull_env() -> std::collections::BTreeMap<String, String> {
    PULL_ENV
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect()
}

/// What publishing the current branch would send. Asks the provider, so allow
/// it several seconds.
pub fn prepare(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    remote: Option<&str>,
    base: Option<&str>,
    deadline: Instant,
) -> Result<PullDraft, ControlError> {
    let operation = Operation::PullPrepare {
        workspace: workspace.into(),
        worktree,
        remote: remote.map(Into::into),
        base: base.map(Into::into),
        env: pull_env(),
    };
    match client.call_until(operation, deadline)? {
        Reply::PullDraft { draft } => Ok(*draft),
        _ => Err(ControlError::InvalidReply),
    }
}

pub fn propose(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    title: &str,
    description: &str,
    deadline: Instant,
) -> Result<(), ControlError> {
    let operation = Operation::PullPropose {
        workspace: workspace.into(),
        worktree,
        title: title.into(),
        description: description.into(),
    };
    match client.call_until(operation, deadline)? {
        Reply::PullProposed { .. } => Ok(()),
        _ => Err(ControlError::InvalidReply),
    }
}

/// The links of the current branch, after adding and removing one.
pub fn links(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    add: Option<&str>,
    remove: Option<&str>,
    deadline: Instant,
) -> Result<Vec<RepoLink>, ControlError> {
    let operation = Operation::PullLinks {
        workspace: workspace.into(),
        worktree,
        add: add.map(Into::into),
        remove: remove.map(Into::into),
    };
    match client.call_until(operation, deadline)? {
        Reply::PullLinks { links, .. } => Ok(links),
        _ => Err(ControlError::InvalidReply),
    }
}
