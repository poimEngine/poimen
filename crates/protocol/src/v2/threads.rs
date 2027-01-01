//! Conversations with an agent. Their text is only in these replies, never in
//! the resources that `list_resources` and `watch` show.
use super::git::GitPath;
pub use poimen_domain::thread::{
    Ask, Choice, ChoiceKind, Ending, ItemKind, MAX_THREAD_TITLE, MAX_TOOL_RESULT, ThreadChange,
    ThreadEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HandoffSubmit {
    pub request_id: Uuid,
    pub confirm: String,
    /// The complete prompt. The daemon never appends the suggested history.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HandoffPlan {
    pub thread: Uuid,
    pub from: String,
    pub vendor: String,
    pub mode: String,
    pub context: String,
    pub warning: String,
    pub confirm: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadInfo {
    pub thread: Uuid,
    pub workspace: String,
    /// Empty until someone names it.
    pub title: String,
    pub cwd: GitPath,
    pub created_at_ms: i64,
    /// `idle`, `working` or `cancel_pending`.
    pub phase: String,
    /// Why it is in that phase: how its last turn ended, for example.
    pub reason: String,
    /// The number of its last event.
    pub last: u64,
    /// What it takes from the quota.
    pub bytes: u64,
    /// Who answers. The first message chooses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Messages that wait for their turn.
    #[serde(default)]
    pub queued: u32,
    /// They wait until someone resumes the queue.
    #[serde(default)]
    pub paused: bool,
    /// An agent process is open. The thread cannot be deleted until it closes.
    #[serde(default)]
    pub agent: bool,
    /// The open agent takes corrections during a turn.
    #[serde(default)]
    pub steering: bool,
    /// Requests of the agent that wait for an answer.
    #[serde(default)]
    pub requests: u32,
    /// The role that limits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The mode that the user chose. `thread_access` tells the one that applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// The thread it was forked from (P66).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ThreadFork>,
    /// Its last usage limit, while it waits or is scheduled (P69).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<ThreadLimit>,
    /// The account its agent runs with (#474). Absent when none is registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<ThreadAccount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadFork {
    pub thread: Uuid,
    /// The last turn it copies. Absent: all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Uuid>,
}

/// How much an agent can do without asking, from less to more. The agent
/// applies it to its own tools. It does not isolate the file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Read and plan only.
    Deny,
    /// Ask before each action.
    Ask,
    /// Edit files, and ask before the rest.
    Edit,
    /// Everything without asking.
    Full,
}

impl PermissionMode {
    pub const ALL: [Self; 4] = [Self::Deny, Self::Ask, Self::Edit, Self::Full];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::Edit => "edit",
            Self::Full => "full",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == text)
    }
}

/// What the agent of a thread may do from its next turn on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadAccess {
    pub thread: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The mode that the user chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<PermissionMode>,
    /// No mode goes over it.
    pub ceiling: PermissionMode,
    /// Who sets the ceiling: `flow`, `machine`, `role`, or `none` for an unrestricted standalone chat.
    pub limited_by: String,
    /// The modes that the vendor has under the ceiling.
    pub available: Vec<PermissionMode>,
    /// The mode of the next turn. Without it, and without a `problem`, nobody
    /// said how much `native` allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// The same one as the agent calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<String>,
    /// Why no message can be sent now, as an error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The mode of the open agent, as it calls it. It keeps it until the turn
    /// in progress ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// The account the next agent would run with (#474).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<ThreadAccount>,
    /// When a change applies. It is always `next_turn`.
    pub applies: String,
}

/// A registered account, by reference only: never a credential (#474).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadAccount {
    /// Stable, it survives a rename.
    pub id: String,
    pub provider: String,
    /// Absent once the account is unlinked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// Longest message, as JSON.
pub const MAX_MESSAGE: usize = 60 * 1024;

/// Where a message is now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SentMessage {
    pub thread: Uuid,
    /// Its `request_id`, and the UID of its turn once it starts.
    pub message: Uuid,
    /// `queued`, `removed`, or the phase of its turn: `working`,
    /// `cancel_pending`, `done`, `failed` or `cancelled`. A correction is
    /// `delivering`, `delivered`, `failed` or `cancelled`.
    pub state: String,
    /// Changes with each edit. Pass it to edit the message.
    pub version: u64,
    /// How many messages of the queue go before it.
    pub ahead: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct QueuedMessage {
    pub message: Uuid,
    /// The daemon gives each message of a thread the next place. It never changes.
    pub place: u64,
    pub version: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadQueue {
    pub thread: Uuid,
    /// Changes whenever the queue does.
    pub version: u64,
    pub paused: bool,
    /// In the order in which they will be sent.
    pub messages: Vec<QueuedMessage>,
    /// There are more: pass it as `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

/// Something that the agent needs from the user before it goes on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadRequest {
    pub thread: Uuid,
    pub request: Uuid,
    /// The order in which this machine got its requests. It never changes.
    pub place: u64,
    pub turn: Uuid,
    /// Where it is in the events of its turn.
    pub item: String,
    pub asked_at_ms: i64,
    /// `pending`, `answered`, `cancelled` or `unconfirmed`: answered, but the
    /// agent was lost and nothing says that it got the answer.
    pub state: String,
    pub ask: Ask,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<RequestDecision>,
}

/// Who decided and what. It never holds the words of the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RequestDecision {
    /// The one of the answer.
    pub request_id: Uuid,
    /// Whether it was allowed or answered.
    #[serde(default)]
    pub accepted: bool,
    /// The option that the agent got. Questions have none, nor a rejection when
    /// the agent has no option for that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    pub by: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestAnswer {
    /// The `id` of one of its options.
    Option { id: String },
    /// The fields of a question, by name.
    Form { content: Map<String, Value> },
    /// Always possible, this time only.
    Reject,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadRequests {
    /// Oldest first.
    pub requests: Vec<ThreadRequest>,
    /// There are more: pass it as `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<u64>,
}

/// The checkpoint of the start or the end of a turn (P64, ADR-0022).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnCheckpoint {
    pub turn: Uuid,
    /// `start` or `end`.
    pub edge: String,
    /// `saved`, `failed`, `skipped` (the repository is over its limit) or
    /// `none` (the folder is not in Git).
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Why it failed or was skipped, or the files it left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadCheckpoints {
    pub thread: Uuid,
    /// Recovery points, newest first, including interrupted restores.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<Uuid>,
    /// The last ones, oldest first.
    pub checkpoints: Vec<TurnCheckpoint>,
    /// Older ones left out of this reply.
    #[serde(default)]
    pub omitted: u64,
}

/// Start or end of a completed turn, or the backup of a previous restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RestoreEdge {
    Start,
    End,
    Undo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RestorePlan {
    pub thread: Uuid,
    pub source: Uuid,
    pub edge: RestoreEdge,
    pub write: Vec<String>,
    pub remove: Vec<String>,
    pub staged: Vec<String>,
    pub skipped: Vec<String>,
    pub warning: String,
    /// Repeat the same operation with this token to confirm the exact preview.
    pub confirm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<Uuid>,
}

/// What changed in the folder during a turn: between its two checkpoints.
/// Who changed it is not known; other programs may have written too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnDiff {
    pub thread: Uuid,
    pub turn: Uuid,
    pub stat: String,
    pub patch: String,
    /// The patch was longer and was cut.
    #[serde(default)]
    pub cut: bool,
}

/// The last usage limit of a thread (P69).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadLimit {
    /// The turn that the provider refused.
    pub turn: Uuid,
    /// When the limit ends, if the provider said so as a time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    pub seen_at_ms: i64,
    /// `waiting` (for the operator), `scheduled`, `done` or `cancelled`.
    pub state: String,
    /// What is sent when it goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What one turn cost, as its provider reported it (P68).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnUsage {
    pub turn: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(flatten)]
    pub usage: poimen_domain::thread::Usage,
}

/// The turns of one vendor, account and model together. A token count is
/// absent when any of those turns did not report it. The context window is
/// never added up. `session_cost` adds the last cost of every provider
/// session, and is absent when they used more than one currency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UsageTotal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub turns: u64,
    #[serde(flatten)]
    pub usage: poimen_domain::thread::Usage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadUsage {
    pub thread: Uuid,
    /// The last turns with usage, oldest first.
    pub turns: Vec<TurnUsage>,
    /// Older turns left out of `turns`. The totals count them.
    #[serde(default)]
    pub omitted: u64,
    pub totals: Vec<UsageTotal>,
}

/// What all the conversations of this user take together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadStorage {
    pub used: u64,
    pub quota: u64,
    /// 80 % or more. At 100 % no turn starts until something is deleted.
    pub nearly_full: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadPage {
    /// Newest first.
    pub threads: Vec<ThreadInfo>,
    /// Pass it as `before` to get older ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Uuid>,
    pub storage: ThreadStorage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadEvents {
    pub thread: Uuid,
    /// The number of the thread's last event. While the last one of `events`
    /// is lower, there is more to read now.
    pub last: u64,
    pub events: Vec<ThreadEvent>,
}

/// Local attachment upload limits before encoding for the agent.
pub const MAX_ATTACHMENT_BYTES: usize = 512 * 1024;
pub const MAX_ATTACHMENTS: usize = 16;
