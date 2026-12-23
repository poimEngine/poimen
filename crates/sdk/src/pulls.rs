//! Pull requests through the daemon. Worktree IDs come from `git::open`.
use crate::{ControlClient, ControlError, control::Uuid};
pub use poimen_protocol::v2::pulls::{
    MAX_PULL_DESCRIPTION, MAX_PULL_TITLE, PULL_ENV, PullCommit, PullDraft, PullPublication,
    PullPublicationPhase, RepoLink, RepoLinkKind, RepoProvider,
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

/// Choices for a draft. What is left out is suggested by the daemon.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wanted<'a> {
    pub remote: Option<&'a str>,
    pub base: Option<&'a str>,
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
}

/// What publishing the current branch would send. Asks the provider, so allow
/// it several seconds.
pub fn prepare(
    client: &mut ControlClient,
    workspace: &str,
    worktree: Uuid,
    wanted: Wanted,
    deadline: Instant,
) -> Result<PullDraft, ControlError> {
    let operation = Operation::PullPrepare {
        workspace: workspace.into(),
        worktree,
        remote: wanted.remote.map(Into::into),
        base: wanted.base.map(Into::into),
        title: wanted.title.map(Into::into),
        description: wanted.description.map(Into::into),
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

/// Publish exactly `draft`. `conflict` means that something changed since it
/// was read. Follow the work with `publication`, using the same `request_id`.
pub fn publish(
    client: &mut ControlClient,
    workspace: &str,
    draft: &PullDraft,
    unfinished: bool,
    request_id: Uuid,
    deadline: Instant,
) -> Result<PullPublication, ControlError> {
    let operation = Operation::PullPublish {
        workspace: workspace.into(),
        worktree: draft.worktree,
        version: draft.version.clone(),
        request_id,
        remote: draft.remote.clone(),
        base: draft.base.clone(),
        title: draft.title.clone(),
        description: draft.description.clone(),
        draft: unfinished,
        env: pull_env(),
    };
    publication(client, operation, deadline)
}

/// Send `pull_publish`, `pull_publish_status` or `pull_publish_cancel`.
pub fn publication(
    client: &mut ControlClient,
    operation: Operation,
    deadline: Instant,
) -> Result<PullPublication, ControlError> {
    match client.call_until(operation, deadline)? {
        Reply::PullPublication { publication } => Ok(publication),
        _ => Err(ControlError::InvalidReply),
    }
}
