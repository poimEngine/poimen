//! Resource operations use a dedicated connection. Legacy daemons negotiate
//! session v1, where only existing reads can be performed.
use crate::{PoimenClient, SdkError};
use poimen_local::deadline::monotonic_ms;
pub use poimen_protocol::v2::context;
pub use poimen_protocol::v2::history;
pub use poimen_protocol::v2::native;
pub use poimen_protocol::v2::quota;
pub use poimen_protocol::v2::threads::RequestDecision;
pub use poimen_protocol::v2::{Dependency, Node, Operation, Plan, Reply, Resource, Selector, Uuid};
use poimen_protocol::v2::{MAX_DEADLINE_MS, Request, Response, VERSIONS};
pub use poimen_protocol::watch::{Change, Frame, Next, Page};
use std::{fmt, path::Path, time::Instant};

#[derive(Debug)]
pub enum ControlError {
    Transport(SdkError),
    UnsupportedVersion {
        negotiated: u32,
        method: &'static str,
    },
    MissingCapability(&'static str),
    DeadlineExpired,
    Rejected {
        code: String,
        message: String,
    },
    /// Someone answered this request of an agent before.
    Answered(RequestDecision),
    InvalidReply,
}

impl From<SdkError> for ControlError {
    fn from(error: SdkError) -> Self {
        if error.is_timeout() {
            Self::DeadlineExpired
        } else {
            Self::Transport(error)
        }
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            Self::UnsupportedVersion { negotiated, method } => {
                write!(f, "{method} requires v2, negotiated v{negotiated}")
            }
            Self::MissingCapability(method) => write!(f, "missing capability {method}"),
            Self::DeadlineExpired => f.write_str("control deadline expired"),
            Self::Rejected { code, message } => write!(f, "{code}: {message}"),
            Self::Answered(first) => write!(f, "conflict: answered before by {}", first.by),
            Self::InvalidReply => f.write_str("unexpected control reply"),
        }
    }
}
impl std::error::Error for ControlError {}

pub struct ControlClient(PoimenClient);

impl ControlClient {
    pub fn connect_until(socket: &Path, deadline: Instant) -> Result<Self, ControlError> {
        Ok(Self(PoimenClient::connect_versions(
            socket, deadline, VERSIONS,
        )?))
    }

    pub fn protocol_version(&self) -> u32 {
        self.0.protocol_version()
    }
    /// Connection-scoped methods advertised by the authenticated daemon.
    pub fn capabilities(&self) -> &[String] {
        &self.0.capabilities
    }

    pub fn supports(&self, method: &str) -> bool {
        self.0.supports(method)
    }

    /// Repeating the same message, position and bytes resumes from the daemon's
    /// last confirmed block, including after a lost final acknowledgement.
    pub fn upload_attachment_until(
        &mut self,
        message_uid: Uuid,
        position: u32,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<Uuid, ControlError> {
        use poimen_protocol::v2::artifacts::{ARTIFACT_CHUNK_BYTES, ArtifactChunk};
        use sha2::{Digest, Sha256};
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        let key = Sha256::new()
            .chain_update(b"poimen:attachment:v1")
            .chain_update(message_uid.as_bytes())
            .chain_update(position.to_be_bytes())
            .chain_update(sha256)
            .finalize();
        let uid = Uuid::from_slice(&key[..16]).map_err(|_| ControlError::InvalidReply)?;
        let begin = Operation::AttachmentBegin {
            uid,
            message_uid,
            size: bytes.len() as u64,
            sha256,
        };
        let Reply::AttachmentOffset { confirmed, .. } = self.call_until(begin, deadline)? else {
            return Err(ControlError::InvalidReply);
        };
        let mut offset = confirmed;
        for block in bytes[confirmed as usize..].chunks(ARTIFACT_CHUNK_BYTES) {
            let append = Operation::AttachmentAppend {
                uid,
                offset,
                data: ArtifactChunk::encode(block),
            };
            self.call_until(append, deadline)?;
            offset += block.len() as u64;
        }
        Ok(uid)
    }

    pub fn native_accounts_until(
        &mut self,
        account: Option<String>,
        deadline: Instant,
    ) -> Result<Vec<native::NativeAccount>, ControlError> {
        let Reply::NativeAccounts { accounts } =
            self.call_until(Operation::NativeAccounts { account }, deadline)?
        else {
            return Err(ControlError::InvalidReply);
        };
        Ok(accounts)
    }

    pub fn native_models_until(
        &mut self,
        account: String,
        deadline: Instant,
    ) -> Result<Vec<String>, ControlError> {
        let Reply::NativeModels { models, .. } =
            self.call_until(Operation::NativeModels { account }, deadline)?
        else {
            return Err(ControlError::InvalidReply);
        };
        Ok(models)
    }

    /// Query plan quota percentages, windows and resets for registered accounts (#475).
    pub fn account_quota_until(
        &mut self,
        provider: Option<String>,
        account: Option<String>,
        refresh: bool,
        deadline: Instant,
    ) -> Result<Vec<quota::AccountQuotaReport>, ControlError> {
        let Reply::AccountQuota { accounts } = self.call_until(
            Operation::AccountQuota {
                provider,
                account,
                refresh,
            },
            deadline,
        )?
        else {
            return Err(ControlError::InvalidReply);
        };
        Ok(accounts)
    }

    /// Query historical account quota samples and local Poimen activity (#476).
    #[allow(clippy::too_many_arguments)]
    pub fn account_usage_history_until(
        &mut self,
        provider: Option<String>,
        account: Option<String>,
        range: history::HistoryRange,
        group_by: history::HistoryGranularity,
        tz_offset_mins: i32,
        as_of_ms: Option<i64>,
        deadline: Instant,
    ) -> Result<history::AccountUsageHistoryReport, ControlError> {
        let Reply::AccountUsageHistory { history } = self.call_until(
            Operation::AccountUsageHistory {
                provider,
                account,
                range,
                group_by,
                tz_offset_mins,
                as_of_ms,
            },
            deadline,
        )?
        else {
            return Err(ControlError::InvalidReply);
        };
        Ok(*history)
    }

    /// Delete locally persisted quota samples for one account (or all when `None`) (#476).
    pub fn clear_quota_history_until(
        &mut self,
        account: Option<String>,
        deadline: Instant,
    ) -> Result<u64, ControlError> {
        let Reply::AccountQuotaHistoryCleared { deleted } =
            self.call_until(Operation::AccountQuotaHistoryClear { account }, deadline)?
        else {
            return Err(ControlError::InvalidReply);
        };
        Ok(deleted)
    }

    /// Keep a single absolute deadline across handshake, pages and retries.
    /// After a partial frame or transport timeout, reconnect before reuse.
    pub fn call_until(
        &mut self,
        operation: Operation,
        deadline: Instant,
    ) -> Result<Reply, ControlError> {
        let deadline =
            deadline.min(Instant::now() + std::time::Duration::from_millis(MAX_DEADLINE_MS));
        let method = operation.capability();
        if self.protocol_version() != 2 {
            if let Operation::ResolvePane { pane } = operation {
                let target = pane.parse().map_err(|_| ControlError::Rejected {
                    code: "invalid_request".into(),
                    message: "invalid pane".into(),
                })?;
                let info = self.0.resolve_pane_until(target, deadline)?;
                let topology = info.topology.ok_or(ControlError::InvalidReply)?;
                return Ok(Reply::Panel {
                    pane,
                    session: info.id.to_string(),
                    workspace: topology.workspace.to_string(),
                    tab: topology.tab.to_string(),
                    machine: topology.machine.to_string(),
                });
            }
            return Err(ControlError::UnsupportedVersion {
                negotiated: self.protocol_version(),
                method,
            });
        }
        if !self.supports(method) {
            return Err(ControlError::MissingCapability(method));
        }
        let clock = monotonic_ms().map_err(SdkError::Io)?;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        if remaining == 0 {
            return Err(ControlError::DeadlineExpired);
        }
        let id = self.0.next_id;
        self.0.next_id += 1;
        let req = Request {
            id,
            deadline_ms: clock + remaining.min(MAX_DEADLINE_MS as u128) as u64,
            operation,
        };
        let response: Response = self
            .0
            .stream
            .exchange(&req, deadline)
            .map_err(SdkError::Frame)?;
        if response.id != id {
            return Err(ControlError::InvalidReply);
        }
        match response.result {
            Reply::Error { code, .. } if code == "deadline_expired" => {
                Err(ControlError::DeadlineExpired)
            }
            Reply::Error {
                decision: Some(first),
                ..
            } => Err(ControlError::Answered(first)),
            Reply::Error { code, message, .. } => Err(ControlError::Rejected { code, message }),
            reply if matches_request(&req.operation, &reply) => Ok(reply),
            _ => Err(ControlError::InvalidReply),
        }
    }
}

fn matches_request(op: &Operation, reply: &Reply) -> bool {
    match (op, reply) {
        (Operation::FlowLibrary { command, .. }, Reply::FlowLibrary { result }) => {
            crate::library::matches(command, result)
        }
        (
            Operation::ClientManage { workspace, command },
            Reply::Clients {
                workspace: returned,
                entries,
                ..
            },
        ) => {
            use poimen_protocol::clients::Manage;
            workspace == returned
                && entries.iter().all(|e| &e.workspace == workspace)
                && match command {
                    Manage::List => true,
                    Manage::Invite {
                        endpoint, rights, ..
                    } => {
                        matches!(entries.as_slice(), [g] if &g.endpoint == endpoint && &g.rights == rights)
                    }
                    Manage::Revoke { id } => matches!(entries.as_slice(), [g] if &g.id == id),
                }
        }
        (Operation::ListResources { selector, .. }, Reply::Resources { page }) => {
            page.items.iter().all(|r| selector.matches(r))
        }
        (
            Operation::GetResource { workspace, uid } | Operation::AttentionRead { workspace, uid },
            Reply::Resource { resource },
        ) => resource.uid == *uid && resource.workspace == *workspace,
        (Operation::Watch { selector, .. }, Reply::Watched { frame }) => {
            match frame.as_ref().map(|f| &f.change) {
                Some(Change::Added { resource } | Change::Modified { resource }) => {
                    selector.matches(resource)
                }
                _ => true,
            }
        }
        (Operation::CancelWatch { .. }, Reply::WatchCancelled { .. }) => true,
        (Operation::PatternStart { request_id, .. }, Reply::Committed { uid, .. }) => {
            request_id == uid
        }
        (Operation::PatternResume { run_uid, .. }, Reply::Committed { uid, .. }) => run_uid == uid,
        (
            Operation::PatternConsult { .. }
            | Operation::WorkAsk { .. }
            | Operation::WorkAnswer { .. },
            Reply::Committed { .. },
        ) => true,
        (
            Operation::WorkQuestion {
                workspace,
                question_uid,
            },
            Reply::Question { question },
        ) => workspace == &question.workspace && question_uid == &question.uid,
        (
            Operation::PatternSubmit {
                attempt_uid,
                sha256,
                ..
            },
            Reply::PatternSubmitted {
                attempt_uid: id,
                sha256: hash,
            },
        ) => attempt_uid == id && sha256 == hash,
        (
            Operation::PatternOutput { run_uid, node, .. },
            Reply::PatternValue {
                run_uid: id,
                node: name,
                ..
            },
        ) => run_uid == id && node == name,
        (Operation::Apply { plan, .. }, Reply::Committed { uid, .. }) => plan.run_uid == *uid,
        (Operation::Cancel { run_uid, .. }, Reply::Committed { uid, .. }) => run_uid == uid,
        (
            Operation::ResolvePane { pane },
            Reply::Panel {
                pane: actual,
                workspace,
                tab,
                session,
                ..
            },
        ) => {
            pane == actual
                && pane.parse::<crate::PaneId>().is_ok_and(|p| {
                    p.workspace().to_string() == *workspace
                        && tab
                            .parse::<crate::TabId>()
                            .is_ok_and(|t| t.workspace() == p.workspace())
                })
                && session.parse::<crate::SessionId>().is_ok()
        }
        (Operation::GitOpen { .. }, Reply::GitWorktrees { .. }) => true,
        (Operation::GitStatus { worktree, .. }, Reply::GitStatus { status }) => {
            *worktree == status.worktree
        }
        (Operation::GitDiff { worktree, .. }, Reply::GitDiff { diff }) => {
            *worktree == diff.worktree
        }
        (
            Operation::GitStage { worktree, .. } | Operation::GitUnstage { worktree, .. },
            Reply::GitChanged { worktree: id, .. },
        ) => worktree == id,
        (
            Operation::GitCommit { request_id, .. }
            | Operation::GitCommitStatus { request_id, .. }
            | Operation::GitCommitCancel { request_id, .. },
            Reply::GitCommit { commit },
        ) => *request_id == commit.request_id,
        (Operation::FilesOpen { .. }, Reply::FilesRoot { .. }) => true,
        (Operation::FilesList { root, .. }, Reply::FilesList { files }) => *root == files.root,
        (Operation::FilesFind { root, .. }, Reply::FilesFound { matches }) => *root == matches.root,
        (Operation::FilesRead { root, .. }, Reply::FilesContent { content }) => {
            *root == content.root
        }
        (Operation::FilesSave { root, .. }, Reply::FilesSaved { saved }) => *root == saved.root,
        (
            Operation::ArtifactManifest { artifact_uid, .. },
            Reply::ArtifactManifest { manifest },
        ) => *artifact_uid == manifest.artifact_uid,
        (
            Operation::ArtifactChunk {
                artifact_uid,
                path,
                offset,
                ..
            },
            Reply::ArtifactChunk { chunk },
        ) => *artifact_uid == chunk.artifact_uid && *path == chunk.path && *offset == chunk.offset,
        (Operation::PullPrepare { worktree, .. }, Reply::PullDraft { draft }) => {
            *worktree == draft.worktree
        }
        (Operation::PullPropose { worktree, .. }, Reply::PullProposed { worktree: id }) => {
            worktree == id
        }
        (
            Operation::PullPublish { request_id, .. }
            | Operation::PullPublishStatus { request_id, .. }
            | Operation::PullPublishCancel { request_id, .. },
            Reply::PullPublication { publication },
        ) => *request_id == publication.request_id,
        (Operation::FanoutStart { request_id, .. }, Reply::Fanout { fanout }) => {
            *request_id == fanout.fanout
        }
        (
            Operation::FanoutGet { fanout }
            | Operation::FanoutCancel { fanout }
            | Operation::FanoutDiscard {
                fanout,
                confirm: Some(_),
                ..
            },
            Reply::Fanout { fanout: info },
        ) => *fanout == info.fanout,
        (Operation::FanoutList { workspace }, Reply::Fanouts { fanouts }) => workspace
            .as_ref()
            .is_none_or(|w| fanouts.iter().all(|f| f.workspace == *w)),
        (Operation::FanoutPick { confirm: None, .. }, Reply::FanoutPickPreview { .. })
        | (Operation::FanoutDiscard { confirm: None, .. }, Reply::FanoutDiscardPreview { .. }) => {
            true
        }
        (
            Operation::FanoutPick {
                fanout,
                confirm: Some(_),
                ..
            },
            Reply::FanoutPicked { fanout: info, .. },
        ) => *fanout == info.fanout,
        (Operation::ThreadCreate { request_id, .. }, Reply::Thread { thread }) => {
            *request_id == thread.thread
        }
        (
            Operation::ThreadGet { thread }
            | Operation::ThreadRename { thread, .. }
            | Operation::ThreadClose { thread },
            Reply::Thread { thread: info },
        ) => *thread == info.thread,
        (
            Operation::ThreadAccess { thread, .. } | Operation::ThreadSetMode { thread, .. },
            Reply::ThreadAccess { access },
        ) => *thread == access.thread,
        (Operation::ThreadList { workspace, .. }, Reply::Threads { page }) => workspace
            .as_ref()
            .is_none_or(|w| page.threads.iter().all(|t| t.workspace == *w)),
        // The cursor is only as good as the order of the events after it.
        (Operation::ThreadRead { thread, after, .. }, Reply::ThreadEvents { page }) => {
            *thread == page.thread
                && page
                    .events
                    .iter()
                    .zip(after.saturating_add(1)..)
                    .all(|(e, seq)| e.seq == seq)
        }
        (Operation::ThreadDelete { thread }, Reply::ThreadDeleted { thread: id }) => thread == id,
        (
            Operation::ThreadHandoff {
                thread,
                vendor,
                submit: None,
            },
            Reply::ThreadHandoff { handoff },
        ) => *thread == handoff.thread && *vendor == handoff.vendor,
        (
            Operation::ThreadHandoff {
                thread,
                submit: Some(submit),
                ..
            },
            Reply::ThreadMessage { message },
        ) => *thread == message.thread && submit.request_id == message.message,
        (Operation::ThreadContext { thread, command }, Reply::ThreadContext { context }) => {
            use context::Command::*;
            *thread == context.scope.thread
                && match command {
                    Preview { selection } => {
                        selection.turn == context.scope.turn
                            && selection.machine == context.scope.machine
                            && selection.provider == context.scope.provider
                            && selection.role == context.scope.role
                    }
                    Status { attempt }
                    | Approve { attempt, .. }
                    | Fetch { attempt, .. }
                    | Revoke { attempt } => *attempt == context.scope.attempt,
                }
        }
        (Operation::ThreadUsage { thread }, Reply::ThreadUsage { usage }) => {
            *thread == usage.thread
        }
        (Operation::ThreadCheckpoints { thread }, Reply::ThreadCheckpoints { checkpoints }) => {
            *thread == checkpoints.thread
        }
        (
            Operation::ThreadRestore {
                thread,
                source,
                edge,
                confirm,
                ..
            },
            Reply::ThreadRestore { restore },
        ) => {
            *thread == restore.thread
                && *source == restore.source
                && *edge == restore.edge
                && confirm
                    .as_ref()
                    .is_none_or(|token| *token == restore.confirm)
                && confirm.is_some() == restore.backup.is_some()
        }
        (Operation::ThreadDiff { thread, turn }, Reply::ThreadDiff { diff }) => {
            *thread == diff.thread && *turn == diff.turn
        }
        (Operation::ThreadContinue { thread, .. }, Reply::Thread { thread: info }) => {
            *thread == info.thread
        }
        (
            Operation::ThreadFork {
                thread, request_id, ..
            },
            Reply::Thread { thread: info },
        ) => {
            *request_id == info.thread
                && info
                    .forked_from
                    .as_ref()
                    .is_some_and(|f| f.thread == *thread)
        }
        (
            Operation::AttachmentBegin { uid, size, .. },
            Reply::AttachmentOffset { uid: id, confirmed },
        ) => {
            uid == id
                && confirmed <= size
                && (confirmed == size
                    || confirmed.is_multiple_of(
                        poimen_protocol::v2::artifacts::ARTIFACT_CHUNK_BYTES as u64,
                    ))
        }
        (
            Operation::AttachmentAppend { uid, offset, data },
            Reply::AttachmentOffset { uid: id, confirmed },
        ) => {
            uid == id
                && poimen_protocol::v2::artifacts::ArtifactChunk::decode(data)
                    .is_some_and(|block| offset.checked_add(block.len() as u64) == Some(*confirmed))
        }
        (
            Operation::ThreadSend {
                thread,
                request_id: uid,
                ..
            }
            | Operation::ThreadSendAttached {
                thread,
                request_id: uid,
                ..
            }
            | Operation::ThreadSteer {
                thread,
                request_id: uid,
                ..
            }
            | Operation::ThreadMessageEdit {
                thread,
                message: uid,
                ..
            }
            | Operation::ThreadMessageRemove {
                thread,
                message: uid,
            }
            | Operation::ThreadInterrupt { thread, turn: uid },
            Reply::ThreadMessage { message },
        ) => *thread == message.thread && *uid == message.message,
        (
            Operation::ThreadQueue { thread, .. }
            | Operation::ThreadQueueClear { thread, .. }
            | Operation::ThreadQueueResume { thread, .. },
            Reply::ThreadQueue { queue },
        ) => *thread == queue.thread,
        (Operation::ThreadRequests { thread, after, .. }, Reply::ThreadRequests { page }) => page
            .requests
            .iter()
            .all(|r| thread.is_none_or(|t| t == r.thread) && r.place > *after),
        (
            Operation::ThreadAnswer {
                thread,
                request: uid,
                request_id,
                ..
            },
            Reply::ThreadRequest { request },
        ) => {
            *thread == request.thread
                && *uid == request.request
                && request
                    .decision
                    .as_ref()
                    .is_some_and(|d| d.request_id == *request_id)
        }
        (Operation::PullLinks { worktree, .. }, Reply::PullLinks { worktree: id, .. }) => {
            worktree == id
        }
        (Operation::NativeAccounts { account }, Reply::NativeAccounts { accounts }) => accounts
            .iter()
            .all(|a| account.as_ref().is_none_or(|s| s == &a.id || s == &a.alias)),
        (
            Operation::NativeModels { account },
            Reply::NativeModels {
                account: returned, ..
            },
        ) => account == returned,
        (Operation::AccountQuota { .. }, Reply::AccountQuota { .. }) => true,
        (Operation::AccountUsageHistory { .. }, Reply::AccountUsageHistory { .. }) => true,
        (Operation::AccountQuotaHistoryClear { .. }, Reply::AccountQuotaHistoryCleared { .. }) => {
            true
        }
        _ => false,
    }
}
