//! Authenticated local resource control. The v1 session and holder APIs
//! continue to use their existing negotiations and their own connections.
use crate::watch::{Frame, Page};
pub mod artifacts;
pub mod context;
pub mod fanout;
pub mod files;
pub mod git;
pub mod history;
pub mod library;
pub mod native;
pub mod pulls;
pub mod quota;
pub mod threads;
use artifacts::{ArtifactChunk, ArtifactManifest};
use fanout::{AttemptSpec, DiscardItem, FanoutInfo};
use files::{FileContent, FileList, FileMatches, FileSaved};
use git::{GitCommitState, GitDiff, GitPage, GitPath, GitSection, GitStatus, GitWorktree};
pub use poimen_domain::{
    lifecycle::{Dependency, Node, Plan},
    resource::Resource,
};
use pulls::{PullDraft, PullPublication, RepoLink};
use serde::{Deserialize, Serialize};
use threads::{
    PermissionMode, RequestAnswer, RequestDecision, SentMessage, ThreadAccess, ThreadCheckpoints,
    ThreadEvents, ThreadInfo, ThreadPage, ThreadQueue, ThreadRequest, ThreadRequests, ThreadUsage,
    TurnDiff,
};
pub use uuid::Uuid;

pub const VERSIONS: &[u32] = &[2, 1];
pub const CAPABILITIES: &[&str] = &[
    "client_manage",
    library::CAPABILITY,
    "list_resources",
    "get_resource",
    "watch",
    "cancel_watch",
    "apply",
    "cancel",
    crate::RESOLVE_PANE,
    "pattern_start",
    "pattern_submit",
    "pattern_output",
    "pattern_consult",
    "pattern_resume",
    "work_ask",
    "work_question",
    "work_answer",
    "git_open",
    "git_status",
    "git_diff",
    "git_stage",
    "git_unstage",
    "git_commit",
    "git_commit_status",
    "git_commit_cancel",
    "files_open",
    "files_list",
    "files_find",
    "files_read",
    "files_save",
    "pull_prepare",
    "pull_propose",
    "pull_links",
    "pull_publish",
    "pull_publish_status",
    "pull_publish_cancel",
    "fanout_start",
    "fanout_get",
    "fanout_list",
    "fanout_cancel",
    "fanout_pick",
    "fanout_discard",
    "thread_create",
    "thread_get",
    "thread_list",
    "thread_read",
    "thread_rename",
    "thread_delete",
    "thread_send",
    "attachment_begin",
    "attachment_append",
    "thread_send_attached",
    "thread_queue",
    "thread_message_edit",
    "thread_message_remove",
    "thread_queue_clear",
    "thread_queue_resume",
    "thread_interrupt",
    "thread_close",
    "thread_steer",
    "thread_requests",
    "thread_answer",
    "thread_access",
    "thread_set_mode",
    "attention_read",
    "thread_handoff",
    "thread_context",
    "thread_usage",
    "native_accounts",
    "native_models",
    "account_quota",
    "account_usage_history",
    "account_quota_history_clear",
    "thread_fork",
    "thread_checkpoints",
    "thread_diff",
    "thread_restore",
    "thread_continue",
    "artifact_manifest",
    "artifact_chunk",
];
pub const MAX_WAIT_MS: u32 = 15_000;
pub const MAX_DEADLINE_MS: u64 = 60_000;
// Allow space for the outer response ID, variant and payload key.
pub const ENVELOPE_BUDGET: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Selector {
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: u64,
    /// Absolute CLOCK_MONOTONIC milliseconds on the local host.
    pub deadline_ms: u64,
    pub operation: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    FlowLibrary {
        workspace: String,
        scope: library::Scope,
        command: library::Command,
    },
    /// Only the local operator can issue, inspect or withdraw client grants.
    ClientManage {
        workspace: String,
        command: crate::clients::Manage,
    },
    ListResources {
        selector: Selector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation: Option<String>,
    },
    GetResource {
        workspace: String,
        uid: Uuid,
    },
    Watch {
        selector: Selector,
        cursor: String,
        watch_id: Uuid,
        wait_ms: u32,
    },
    CancelWatch {
        workspace: String,
        watch_id: Uuid,
    },
    /// Submit an immutable graph. Process observations remain internal.
    Apply {
        workspace: String,
        request_id: Uuid,
        plan: Plan,
    },
    Cancel {
        workspace: String,
        request_id: Uuid,
        run_uid: Uuid,
        expected_version: u64,
    },
    /// Only the operator can enable launch. The request UUID is also the Run UID.
    PatternStart {
        request_id: Uuid,
        workspace: String,
        cwd: String,
        flow: poimen_domain::flow::Flow,
        input_revision: String,
        goal: String,
    },
    PatternSubmit {
        attempt_uid: Uuid,
        input_revision: String,
        format: String,
        payload: String,
        sha256: String,
    },
    PatternOutput {
        workspace: String,
        run_uid: Uuid,
        node: String,
    },
    PatternConsult {
        attempt_uid: Uuid,
        request_id: Uuid,
        evidence_ref: String,
    },
    PatternResume {
        workspace: String,
        run_uid: Uuid,
        request_id: Uuid,
        expected_version: u64,
    },
    WorkAsk {
        attempt_uid: Uuid,
        request_id: Uuid,
        text: String,
    },
    WorkQuestion {
        workspace: String,
        question_uid: Uuid,
    },
    WorkAnswer {
        workspace: String,
        question_uid: Uuid,
        request_id: Uuid,
        text: String,
    },
    ResolvePane {
        pane: String,
    },
    /// List the worktrees around an absolute directory. A managed agent omits
    /// `root` and gets only its own worktree.
    GitOpen {
        workspace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root: Option<GitPath>,
    },
    GitStatus {
        workspace: String,
        worktree: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_rev: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    /// `max_bytes` bounds the work, not only the reply.
    GitDiff {
        workspace: String,
        worktree: Uuid,
        path: GitPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renamed_from: Option<GitPath>,
        section: GitSection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_rev: Option<String>,
        max_bytes: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    /// `version` is the one in the status the caller acted on.
    GitStage {
        workspace: String,
        worktree: Uuid,
        version: String,
        path: GitPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renamed_from: Option<GitPath>,
    },
    GitUnstage {
        workspace: String,
        worktree: Uuid,
        version: String,
        path: GitPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renamed_from: Option<GitPath>,
    },
    /// Answers as soon as Git starts. A repeated `request_id` never commits twice.
    GitCommit {
        workspace: String,
        worktree: Uuid,
        version: String,
        request_id: Uuid,
        message: String,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    GitCommitStatus {
        workspace: String,
        request_id: Uuid,
        wait_ms: u32,
    },
    GitCommitCancel {
        workspace: String,
        request_id: Uuid,
    },
    /// Name an absolute directory, inside a repository or not. A managed agent
    /// omits `root` and gets its own worktree.
    FilesOpen {
        workspace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root: Option<GitPath>,
    },
    /// One directory. Without `path`, the root.
    FilesList {
        workspace: String,
        root: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<GitPath>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    FilesFind {
        workspace: String,
        root: Uuid,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    FilesRead {
        workspace: String,
        root: Uuid,
        path: GitPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    /// Replace an existing file. `version` is the one that was read. The parts
    /// go in order on one connection, and only the `last` one touches the file.
    FilesSave {
        workspace: String,
        root: Uuid,
        path: GitPath,
        version: String,
        /// Base64, at most `FILE_PAGE_BYTES` once decoded.
        data: String,
        last: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<GitPage>,
    },
    /// Fetch the authorized artifact manifest for a delegated attempt (P17, A27).
    ArtifactManifest {
        workspace: String,
        artifact_uid: Uuid,
    },
    /// Pull one resumable chunk (at most `ARTIFACT_CHUNK_BYTES`) of an authorized artifact file.
    ArtifactChunk {
        workspace: String,
        artifact_uid: Uuid,
        path: String,
        offset: u64,
        max_bytes: u32,
    },
    /// Show what a pull request from this branch would publish. Sends nothing.
    PullPrepare {
        workspace: String,
        worktree: Uuid,
        /// Without it, the branch's own remote and then `origin`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<String>,
        /// Without it, the repository's default branch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        /// Use this text instead of the suggested one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    /// Suggest the text for the current branch. An agent can do this in its
    /// own worktree. It replaces the previous suggestion.
    PullPropose {
        workspace: String,
        worktree: Uuid,
        title: String,
        description: String,
    },
    /// The pull requests and issues linked to the current branch, after adding
    /// `add` and dropping `remove`. Both are web addresses.
    PullLinks {
        workspace: String,
        worktree: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove: Option<String>,
    },
    /// Push the commit of a draft, never by force, and open its pull request.
    /// If the branch already has one, only push. Everything repeats the draft,
    /// and `version` proves that nothing changed since it was read. Answers as
    /// soon as the work starts.
    PullPublish {
        workspace: String,
        worktree: Uuid,
        version: String,
        request_id: Uuid,
        remote: String,
        base: String,
        title: String,
        description: String,
        /// Open it as a draft. Ignored when it already exists.
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    PullPublishStatus {
        workspace: String,
        request_id: Uuid,
        wait_ms: u32,
    },
    PullPublishCancel {
        workspace: String,
        request_id: Uuid,
    },
    /// Give one task to several agents, each in its own worktree.
    /// `request_id` is also the UID of the fan-out, so a repeated request
    /// returns the same one.
    FanoutStart {
        workspace: String,
        request_id: Uuid,
        /// A folder of the repository to fan out from, as in `ThreadCreate`.
        cwd: GitPath,
        task: String,
        #[serde(default)]
        attempts: Vec<AttemptSpec>,
        /// The command and its arguments, run on each finished attempt.
        #[serde(default)]
        checks: Vec<String>,
    },
    FanoutGet {
        fanout: Uuid,
    },
    FanoutList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    /// Stop every running attempt.
    FanoutCancel {
        fanout: Uuid,
    },
    /// Without `confirm`, preview the pull request of one attempt. With it,
    /// commit and publish.
    FanoutPick {
        fanout: Uuid,
        attempt: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
        /// Use this text instead of the suggested one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Open it as a draft.
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    /// Without `confirm`, list what would be removed. No `attempts` means every
    /// attempt that was not picked.
    FanoutDiscard {
        fanout: Uuid,
        #[serde(default)]
        attempts: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
    },
    /// Open an empty conversation. `request_id` is also its UID, so a repeated
    /// request returns the same one.
    ThreadCreate {
        workspace: String,
        request_id: Uuid,
        #[serde(default)]
        title: String,
        cwd: GitPath,
        /// A role of the configuration, whose ceiling limits the conversation.
        /// It never changes. The role gives nothing else.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        /// Without it, the `acp_mode` of the vendor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<PermissionMode>,
        /// An alias or id of a registered account (#474). Without it, the
        /// first message uses the default account of its vendor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// A new thread `request_id` that goes on from `thread` up to `turn` (all of
    /// it without one). The agent copies its session when it can and the fork
    /// starts at the end; otherwise it reads a summary. `thread` does not
    /// change. `worktree` gives it a new Git worktree from `HEAD`.
    ThreadFork {
        thread: Uuid,
        request_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<Uuid>,
        #[serde(default)]
        title: String,
        #[serde(default)]
        worktree: bool,
    },
    /// The checkpoints of the turns of a thread (P64): saved, failed, skipped
    /// or none (not in Git).
    ThreadCheckpoints {
        thread: Uuid,
    },
    /// Preview file changes or confirm the exact preview returned for this source.
    ThreadRestore {
        thread: Uuid,
        source: Uuid,
        edge: threads::RestoreEdge,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm: Option<String>,
    },
    /// What changed in the folder of the thread during `turn`, between its two
    /// checkpoints. It does not say who changed it.
    ThreadDiff {
        thread: Uuid,
        turn: Uuid,
    },
    /// Allow the thread to go on once, with `text`, when its usage limit ends
    /// (P69). Only a limit whose end the provider said, and that has not come.
    /// Sending, interrupting or closing the thread cancels it.
    ThreadContinue {
        thread: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// What the agent of the thread may do, and why.
    ThreadAccess {
        thread: Uuid,
        /// Before the first message, the vendor that it would have.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
    },
    /// Choose the mode from the next turn on, also for the messages that wait.
    /// The turn in progress keeps the one that it has.
    ThreadSetMode {
        thread: Uuid,
        mode: PermissionMode,
    },
    ThreadGet {
        thread: Uuid,
    },
    /// Without `workspace`, also those of workspaces that no longer exist.
    ThreadList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Uuid>,
    },
    /// The events after number `after`. If there are none yet, wait for them.
    ThreadRead {
        thread: Uuid,
        after: u64,
        wait_ms: u32,
    },
    ThreadRename {
        thread: Uuid,
        title: String,
    },
    /// Remove the conversation and its text for good. After `busy`, repeat it.
    ThreadDelete {
        thread: Uuid,
    },
    /// Reserve a file for a specific message, or resume a matching upload.
    AttachmentBegin {
        uid: Uuid,
        message_uid: Uuid,
        size: u64,
        sha256: [u8; 32],
    },
    /// A base64 block, at most ARTIFACT_CHUNK_BYTES before encoding.
    AttachmentAppend {
        uid: Uuid,
        offset: u64,
        data: String,
    },
    /// Require support for attachments. Never fall back to a text-only send.
    ThreadSendAttached {
        thread: Uuid,
        request_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
        text: String,
        attachments: Vec<Uuid>,
    },
    /// Send a message to the agent, or leave it in the queue while there is a
    /// turn in progress. `request_id` is also the UID of its turn, so repeating
    /// it returns what became of the message and never sends it twice.
    ThreadSend {
        thread: Uuid,
        request_id: Uuid,
        /// A vendor of the user's configuration with `acp_mode`. The first
        /// message needs it, and it stays with the thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
        text: String,
    },
    /// The messages after place `after`. With `seen`, wait until the version of
    /// the queue is another one.
    ThreadQueue {
        thread: Uuid,
        #[serde(default)]
        after: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<u64>,
        #[serde(default)]
        wait_ms: u32,
    },
    /// Replace the text of a queued message. `version` is the one you read.
    ThreadMessageEdit {
        thread: Uuid,
        message: Uuid,
        version: u64,
        text: String,
    },
    ThreadMessageRemove {
        thread: Uuid,
        message: Uuid,
    },
    /// Remove every queued message. `version` is the one of the queue.
    ThreadQueueClear {
        thread: Uuid,
        version: u64,
    },
    /// Send again what waits in a paused queue. `version` is the one of the queue.
    ThreadQueueResume {
        thread: Uuid,
        version: u64,
    },
    /// Ask the agent to stop `turn`, and pause the queue. The turn stays in
    /// `cancel_pending` until the agent confirms it.
    ThreadInterrupt {
        thread: Uuid,
        turn: Uuid,
    },
    /// Stop the agent process of the thread. Its next one remembers nothing.
    ThreadClose {
        thread: Uuid,
    },
    /// Give the agent more text while it works on `turn`. It is never queued:
    /// without the capability the answer is `steering_unsupported`. In the
    /// events it is the item `steer:` and `request_id`, open until the agent
    /// answers and `done` if it took the text.
    ThreadSteer {
        thread: Uuid,
        turn: Uuid,
        request_id: Uuid,
        text: String,
    },
    /// What the agents ask and nobody answered, of every thread or of one.
    /// While there is nothing after place `after`, wait.
    ThreadRequests {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<Uuid>,
        /// Also the answered and the cancelled ones.
        #[serde(default)]
        resolved: bool,
        #[serde(default)]
        after: u64,
        #[serde(default)]
        wait_ms: u32,
    },
    /// Review the context for a new ACP profile or send only the edited text.
    ThreadHandoff {
        thread: Uuid,
        vendor: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submit: Option<threads::HandoffSubmit>,
    },
    /// Operator-only preview, approval and lifecycle of a pinned remote task.
    ThreadContext {
        thread: Uuid,
        command: context::Command,
    },
    /// Tokens, context window and cost of each turn, as the provider reported
    /// them, and their totals by vendor, account and model.
    ThreadUsage {
        thread: Uuid,
    },
    /// Answer a request. Only the first answer reaches the agent. The others
    /// get `conflict` with its decision.
    ThreadAnswer {
        thread: Uuid,
        request: Uuid,
        request_id: Uuid,
        answer: RequestAnswer,
    },
    /// Mark an `Attention` notice read for every client (P62). List and follow
    /// them with `ListResources` and `Watch`, kind `Attention`.
    AttentionRead {
        workspace: String,
        uid: Uuid,
    },
    NativeAccounts {
        account: Option<String>,
    },
    NativeModels {
        account: String,
    },
    /// Query plan quota percentages, windows, resets, credits and spend per account (#475).
    /// Works even when an account has no threads; separate from `thread_usage`.
    AccountQuota {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        /// Request an on-demand refresh (deduplicated across concurrent clients).
        #[serde(default)]
        refresh: bool,
    },
    /// Query historical account quota samples and local Poimen activity by hour/day/week/month (#476).
    AccountUsageHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        range: history::HistoryRange,
        group_by: history::HistoryGranularity,
        #[serde(default)]
        tz_offset_mins: i32,
        /// Optional reference clock timestamp in epoch ms (defaults to daemon wall clock).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of_ms: Option<i64>,
    },
    /// Delete locally stored dated quota samples (for one account or all accounts) (#476).
    AccountQuotaHistoryClear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
}

impl Operation {
    pub fn capability(&self) -> &'static str {
        match self {
            Self::ListResources { .. } => "list_resources",
            Self::GetResource { .. } => "get_resource",
            Self::Watch { .. } => "watch",
            Self::CancelWatch { .. } => "cancel_watch",
            Self::Apply { .. } => "apply",
            Self::Cancel { .. } => "cancel",
            Self::PatternStart { .. } => "pattern_start",
            Self::PatternSubmit { .. } => "pattern_submit",
            Self::PatternOutput { .. } => "pattern_output",
            Self::PatternConsult { .. } => "pattern_consult",
            Self::PatternResume { .. } => "pattern_resume",
            Self::WorkAsk { .. } => "work_ask",
            Self::WorkQuestion { .. } => "work_question",
            Self::WorkAnswer { .. } => "work_answer",
            Self::ResolvePane { .. } => crate::RESOLVE_PANE,
            Self::GitOpen { .. } => "git_open",
            Self::GitStatus { .. } => "git_status",
            Self::GitDiff { .. } => "git_diff",
            Self::GitStage { .. } => "git_stage",
            Self::GitUnstage { .. } => "git_unstage",
            Self::GitCommit { .. } => "git_commit",
            Self::GitCommitStatus { .. } => "git_commit_status",
            Self::GitCommitCancel { .. } => "git_commit_cancel",
            Self::FilesOpen { .. } => "files_open",
            Self::FilesList { .. } => "files_list",
            Self::FilesFind { .. } => "files_find",
            Self::FilesRead { .. } => "files_read",
            Self::FilesSave { .. } => "files_save",
            Self::ArtifactManifest { .. } => "artifact_manifest",
            Self::ArtifactChunk { .. } => "artifact_chunk",
            Self::PullPrepare { .. } => "pull_prepare",
            Self::PullPropose { .. } => "pull_propose",
            Self::PullLinks { .. } => "pull_links",
            Self::PullPublish { .. } => "pull_publish",
            Self::PullPublishStatus { .. } => "pull_publish_status",
            Self::PullPublishCancel { .. } => "pull_publish_cancel",
            Self::FanoutStart { .. } => "fanout_start",
            Self::FanoutGet { .. } => "fanout_get",
            Self::FanoutList { .. } => "fanout_list",
            Self::FanoutCancel { .. } => "fanout_cancel",
            Self::FanoutPick { .. } => "fanout_pick",
            Self::FanoutDiscard { .. } => "fanout_discard",
            Self::ThreadCreate { .. } => "thread_create",
            Self::ThreadGet { .. } => "thread_get",
            Self::ThreadList { .. } => "thread_list",
            Self::ThreadRead { .. } => "thread_read",
            Self::ThreadRename { .. } => "thread_rename",
            Self::ThreadDelete { .. } => "thread_delete",
            Self::ThreadSend { .. } => "thread_send",
            Self::AttachmentBegin { .. } => "attachment_begin",
            Self::AttachmentAppend { .. } => "attachment_append",
            Self::ThreadSendAttached { .. } => "thread_send_attached",
            Self::ThreadQueue { .. } => "thread_queue",
            Self::ThreadMessageEdit { .. } => "thread_message_edit",
            Self::ThreadMessageRemove { .. } => "thread_message_remove",
            Self::ThreadQueueClear { .. } => "thread_queue_clear",
            Self::ThreadQueueResume { .. } => "thread_queue_resume",
            Self::ThreadInterrupt { .. } => "thread_interrupt",
            Self::ThreadClose { .. } => "thread_close",
            Self::ThreadSteer { .. } => "thread_steer",
            Self::ThreadRequests { .. } => "thread_requests",
            Self::ThreadAnswer { .. } => "thread_answer",
            Self::FlowLibrary { .. } => library::CAPABILITY,
            Self::ClientManage { .. } => "client_manage",
            Self::ThreadHandoff { .. } => "thread_handoff",
            Self::ThreadContext { .. } => "thread_context",
            Self::ThreadUsage { .. } => "thread_usage",
            Self::ThreadFork { .. } => "thread_fork",
            Self::ThreadCheckpoints { .. } => "thread_checkpoints",
            Self::ThreadDiff { .. } => "thread_diff",
            Self::ThreadRestore { .. } => "thread_restore",
            Self::ThreadContinue { .. } => "thread_continue",
            Self::ThreadAccess { .. } => "thread_access",
            Self::ThreadSetMode { .. } => "thread_set_mode",
            Self::AttentionRead { .. } => "attention_read",
            Self::NativeAccounts { .. } => "native_accounts",
            Self::NativeModels { .. } => "native_models",
            Self::AccountQuota { .. } => "account_quota",
            Self::AccountUsageHistory { .. } => "account_usage_history",
            Self::AccountQuotaHistoryClear { .. } => "account_quota_history_clear",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Response {
    pub id: u64,
    pub result: Reply,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    FlowLibrary {
        result: library::Answer,
    },
    Clients {
        workspace: String,
        host: Option<String>,
        entries: Vec<crate::clients::Grant>,
    },
    Resources {
        page: Page,
    },
    Resource {
        resource: Resource,
    },
    Watched {
        frame: Option<Frame>,
    },
    WatchCancelled {
        found: bool,
    },
    Committed {
        uid: Uuid,
        resource_version: u64,
        generation: u64,
    },
    PatternSubmitted {
        attempt_uid: Uuid,
        sha256: String,
    },
    PatternValue {
        run_uid: Uuid,
        node: String,
        attempt_uid: Uuid,
        input_revision: String,
        format: String,
        payload: String,
        sha256: String,
    },
    Question {
        question: Question,
    },
    Panel {
        pane: String,
        session: String,
        tab: String,
        workspace: String,
        machine: String,
    },
    GitWorktrees {
        worktrees: Vec<GitWorktree>,
    },
    GitStatus {
        status: GitStatus,
    },
    GitDiff {
        diff: GitDiff,
    },
    /// The version after a stage or unstage.
    GitChanged {
        worktree: Uuid,
        version: String,
    },
    GitCommit {
        commit: GitCommitState,
    },
    FilesRoot {
        root: Uuid,
    },
    FilesList {
        files: FileList,
    },
    FilesFound {
        matches: FileMatches,
    },
    FilesContent {
        content: FileContent,
    },
    FilesSaved {
        saved: FileSaved,
    },
    ArtifactManifest {
        manifest: Box<ArtifactManifest>,
    },
    ArtifactChunk {
        chunk: ArtifactChunk,
    },
    PullDraft {
        draft: Box<PullDraft>,
    },
    PullProposed {
        worktree: Uuid,
    },
    PullLinks {
        worktree: Uuid,
        links: Vec<RepoLink>,
    },
    PullPublication {
        publication: PullPublication,
    },
    Fanout {
        fanout: Box<FanoutInfo>,
    },
    Fanouts {
        fanouts: Vec<FanoutInfo>,
    },
    FanoutPickPreview {
        draft: Box<PullDraft>,
        confirm: String,
    },
    FanoutDiscardPreview {
        items: Vec<DiscardItem>,
        confirm: String,
    },
    FanoutPicked {
        fanout: Box<FanoutInfo>,
        url: String,
    },
    Thread {
        thread: ThreadInfo,
    },
    Threads {
        page: ThreadPage,
    },
    ThreadEvents {
        page: ThreadEvents,
    },
    ThreadDeleted {
        thread: Uuid,
    },
    AttachmentOffset {
        uid: Uuid,
        confirmed: u64,
    },
    ThreadMessage {
        message: SentMessage,
    },
    ThreadQueue {
        queue: ThreadQueue,
    },
    ThreadHandoff {
        handoff: threads::HandoffPlan,
    },
    ThreadContext {
        context: Box<context::Context>,
    },
    ThreadUsage {
        usage: ThreadUsage,
    },
    ThreadCheckpoints {
        checkpoints: ThreadCheckpoints,
    },
    ThreadRestore {
        restore: threads::RestorePlan,
    },
    ThreadDiff {
        diff: TurnDiff,
    },
    ThreadRequests {
        page: ThreadRequests,
    },
    ThreadRequest {
        request: Box<ThreadRequest>,
    },
    ThreadAccess {
        access: Box<ThreadAccess>,
    },
    NativeAccounts {
        accounts: Vec<native::NativeAccount>,
    },
    NativeModels {
        account: String,
        models: Vec<String>,
    },
    AccountQuota {
        accounts: Vec<quota::AccountQuotaReport>,
    },
    AccountUsageHistory {
        history: Box<history::AccountUsageHistoryReport>,
    },
    AccountQuotaHistoryCleared {
        deleted: u64,
    },
    Error {
        code: String,
        message: String,
        /// The answer that came before this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<RequestDecision>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Question {
    pub uid: Uuid,
    pub workspace: String,
    pub run_uid: Uuid,
    pub attempt_uid: Uuid,
    pub node: String,
    pub phase: String,
    pub text: String,
    pub answer: Option<String>,
}

impl Selector {
    pub fn matches(&self, item: &Resource) -> bool {
        self.workspace == item.workspace
            && self.kind.as_ref().is_none_or(|k| k == &item.kind)
            && self.phase.as_ref().is_none_or(|p| p == &item.status.phase)
            && self.target.as_ref().is_none_or(|t| {
                item.spec.get("target").and_then(|v| v.as_str()) == Some(t.as_str())
            })
    }
}
