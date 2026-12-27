//! Daemon handlers for inspecting an issue, previewing before launch, creating a linked thread,
//! and performing separately confirmed issue mutations (P73 / #346).
//!
//! Strictly operator-only (blocked from agent panes in `allowed_for_pane`).

use super::{Shared, err, lock};
use crate::controllers::issue_threads::{
    IssueMutation, issue_mutation_confirmation_token, prepare_issue_thread_preview,
    start_reviewed_issue_thread, verify_issue_mutation_confirmation,
};
use crate::git::{apply_issue_mutation_via_gh, fetch_issue_via_gh};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{ErrorCode, IssueThreadLinkInfo, RequestBody, ResponseBody};

const DEFAULT_THREAD_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

pub(super) fn handle(shared: &Shared, request: RequestBody) -> ResponseBody {
    match request {
        RequestBody::IssuePreview {
            issue_url,
            role,
            worktree,
            instructions,
        } => handle_preview(
            shared,
            &issue_url,
            &role,
            &worktree,
            instructions.as_deref(),
        ),
        RequestBody::IssueStartThread {
            workspace,
            issue_url,
            role,
            worktree,
            reviewed_digest,
            allow_duplicate,
            instructions,
            vendor,
        } => handle_start(
            shared,
            workspace,
            &issue_url,
            &role,
            &worktree,
            &reviewed_digest,
            allow_duplicate,
            instructions.as_deref(),
            &vendor,
        ),
        RequestBody::IssueMutate {
            issue_url,
            action,
            value,
            confirm_token,
        } => handle_mutate(
            &issue_url,
            &action,
            value.as_deref(),
            confirm_token.as_deref(),
        ),
        _ => err(ErrorCode::InvalidRequest, "unsupported issue request"),
    }
}

fn handle_preview(
    shared: &Shared,
    issue_url: &str,
    role: &str,
    worktree: &str,
    instructions: Option<&str>,
) -> ResponseBody {
    let (issue, remote_prs) = match fetch_issue_via_gh(issue_url) {
        Ok(v) => v,
        Err(e) => return err(ErrorCode::InvalidRequest, e),
    };
    let preview = {
        let store = lock(&shared.store);
        prepare_issue_thread_preview(&store, issue, role, worktree, instructions, &remote_prs)
    };
    match preview {
        Ok(p) => ResponseBody::IssuePreview {
            issue_url: p.issue.url,
            repository: p.issue.repository,
            issue_number: p.issue.number,
            title: p.issue.title,
            state: p.issue.state,
            author: p.issue.author,
            labels: p.issue.labels,
            role: p.role,
            worktree: p.worktree,
            existing_threads: p
                .existing_threads
                .into_iter()
                .map(|l| IssueThreadLinkInfo {
                    thread_uid: l.thread_uid.to_string(),
                    issue_url: l.issue_url,
                    role: l.role,
                    worktree_path: l.worktree_path,
                    created_at_ms: l.created_at_ms,
                })
                .collect(),
            existing_prs: p.existing_prs,
            prepared_prompt: p.prepared_prompt,
            review_digest: p.review_digest,
        },
        Err(e) => err(ErrorCode::InvalidRequest, e),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_start(
    shared: &Shared,
    workspace: WorkspaceId,
    issue_url: &str,
    role: &str,
    worktree: &str,
    reviewed_digest: &str,
    allow_duplicate: bool,
    instructions: Option<&str>,
    vendor: &str,
) -> ResponseBody {
    let (issue, remote_prs) = match fetch_issue_via_gh(issue_url) {
        Ok(v) => v,
        Err(e) => return err(ErrorCode::InvalidRequest, e),
    };
    let mut store = lock(&shared.store);
    let preview = match prepare_issue_thread_preview(
        &store,
        issue,
        role,
        worktree,
        instructions,
        &remote_prs,
    ) {
        Ok(p) => p,
        Err(e) => return err(ErrorCode::InvalidRequest, e),
    };
    match start_reviewed_issue_thread(
        &mut store,
        workspace,
        &preview,
        reviewed_digest,
        allow_duplicate,
        None,
        vendor,
        DEFAULT_THREAD_QUOTA_BYTES,
    ) {
        Ok(started) => ResponseBody::IssueThreadStarted {
            thread_uid: started.thread_uid.to_string(),
            message_uid: started.message_uid.to_string(),
            issue_url: started.issue_url,
            role: started.role,
            worktree: started.worktree,
        },
        Err(e) => err(ErrorCode::InvalidState, e),
    }
}

fn handle_mutate(
    issue_url: &str,
    action: &str,
    value: Option<&str>,
    confirm_token: Option<&str>,
) -> ResponseBody {
    let Some(parsed) = crate::git::link(issue_url)
        .filter(|l| l.kind == poimen_protocol::v2::pulls::RepoLinkKind::Issue)
    else {
        return err(
            ErrorCode::InvalidRequest,
            format!("invalid issue URL: {issue_url:?}"),
        );
    };
    let mutation = match IssueMutation::parse(action, value) {
        Ok(m) => m,
        Err(e) => return err(ErrorCode::InvalidRequest, e),
    };
    if confirm_token.is_none() {
        let token = issue_mutation_confirmation_token(&parsed.url, &mutation);
        return ResponseBody::IssueMutationResult {
            issue_url: parsed.url,
            action: mutation.action_name().into(),
            applied: false,
            confirm_token_required: Some(token),
        };
    }
    if let Err(e) = verify_issue_mutation_confirmation(&parsed.url, &mutation, confirm_token) {
        return err(ErrorCode::PermissionDenied, e);
    }
    if let Err(e) = apply_issue_mutation_via_gh(&parsed.url, &mutation) {
        return err(ErrorCode::Internal, e);
    }
    ResponseBody::IssueMutationResult {
        issue_url: parsed.url,
        action: mutation.action_name().into(),
        applied: true,
        confirm_token_required: None,
    }
}
