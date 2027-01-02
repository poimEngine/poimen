//! One task given to several agents, through the daemon. Operator only.
use crate::{ControlClient, ControlError, control::Uuid, git, pulls};
pub use poimen_protocol::v2::fanout::{
    AttemptInfo, AttemptSpec, AttemptState, ChecksState, DiscardItem, FanoutInfo, FanoutState,
    short_id,
};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::{Operation, Reply};
use std::time::Instant;

/// The pull request text of a pick. What is left out is suggested by the
/// daemon, and a confirmation has to repeat the choices of its preview.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wanted<'a> {
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    /// Open it as a draft.
    pub draft: bool,
}

/// `request_id` is a UUIDv7 and becomes the UID of the fan-out.
#[allow(clippy::too_many_arguments)]
pub fn start(
    client: &mut ControlClient,
    workspace: &str,
    request_id: Uuid,
    cwd: GitPath,
    task: &str,
    attempts: Vec<AttemptSpec>,
    checks: Vec<String>,
    deadline: Instant,
) -> Result<FanoutInfo, ControlError> {
    let operation = Operation::FanoutStart {
        workspace: workspace.into(),
        request_id,
        cwd,
        task: task.into(),
        attempts,
        checks,
    };
    one(client, operation, deadline)
}

pub fn get(
    client: &mut ControlClient,
    fanout: Uuid,
    deadline: Instant,
) -> Result<FanoutInfo, ControlError> {
    one(client, Operation::FanoutGet { fanout }, deadline)
}

pub fn list(
    client: &mut ControlClient,
    workspace: Option<&str>,
    deadline: Instant,
) -> Result<Vec<FanoutInfo>, ControlError> {
    let operation = Operation::FanoutList {
        workspace: workspace.map(Into::into),
    };
    match client.call_until(operation, deadline)? {
        Reply::Fanouts { fanouts } => Ok(fanouts),
        _ => Err(ControlError::InvalidReply),
    }
}

pub fn cancel(
    client: &mut ControlClient,
    fanout: Uuid,
    deadline: Instant,
) -> Result<FanoutInfo, ControlError> {
    one(client, Operation::FanoutCancel { fanout }, deadline)
}

/// The pull request `attempt` would open, and the token that publishes it.
pub fn pick_preview(
    client: &mut ControlClient,
    fanout: Uuid,
    attempt: u8,
    wanted: Wanted,
    deadline: Instant,
) -> Result<(pulls::PullDraft, String), ControlError> {
    match client.call_until(picking(fanout, attempt, None, wanted), deadline)? {
        Reply::FanoutPickPreview { draft, confirm } => Ok((*draft, confirm)),
        _ => Err(ControlError::InvalidReply),
    }
}

/// Commit and publish what the preview showed, and give the pull request's
/// URL. Repeating it after a cut finds the same pull request.
pub fn pick(
    client: &mut ControlClient,
    fanout: Uuid,
    attempt: u8,
    confirm: &str,
    wanted: Wanted,
    deadline: Instant,
) -> Result<(FanoutInfo, String), ControlError> {
    match client.call_until(picking(fanout, attempt, Some(confirm), wanted), deadline)? {
        Reply::FanoutPicked { fanout, url } => Ok((*fanout, url)),
        _ => Err(ControlError::InvalidReply),
    }
}

fn picking(fanout: Uuid, attempt: u8, confirm: Option<&str>, wanted: Wanted) -> Operation {
    // For `gh` and the push, and for the commit of what is pending.
    let mut env = pulls::pull_env();
    env.extend(git::commit_env());
    Operation::FanoutPick {
        fanout,
        attempt,
        confirm: confirm.map(Into::into),
        title: wanted.title.map(Into::into),
        description: wanted.description.map(Into::into),
        draft: wanted.draft,
        env,
    }
}

/// What discarding would remove, and the token that removes it. No `attempts`
/// means every one that was not picked.
pub fn discard_preview(
    client: &mut ControlClient,
    fanout: Uuid,
    attempts: &[u8],
    deadline: Instant,
) -> Result<(Vec<DiscardItem>, String), ControlError> {
    let operation = Operation::FanoutDiscard {
        fanout,
        attempts: attempts.to_vec(),
        confirm: None,
    };
    match client.call_until(operation, deadline)? {
        Reply::FanoutDiscardPreview { items, confirm } => Ok((items, confirm)),
        _ => Err(ControlError::InvalidReply),
    }
}

/// Remove exactly what the preview listed, for the same `attempts`.
pub fn discard(
    client: &mut ControlClient,
    fanout: Uuid,
    attempts: &[u8],
    confirm: &str,
    deadline: Instant,
) -> Result<FanoutInfo, ControlError> {
    let operation = Operation::FanoutDiscard {
        fanout,
        attempts: attempts.to_vec(),
        confirm: Some(confirm.into()),
    };
    one(client, operation, deadline)
}

fn one(
    client: &mut ControlClient,
    operation: Operation,
    deadline: Instant,
) -> Result<FanoutInfo, ControlError> {
    match client.call_until(operation, deadline)? {
        Reply::Fanout { fanout } => Ok(*fanout),
        _ => Err(ControlError::InvalidReply),
    }
}
