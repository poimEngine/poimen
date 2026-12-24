//! Conversations with an agent. Their text is only in these replies, never in
//! the resources that `list_resources` and `watch` show.
use super::git::GitPath;
pub use poimen_domain::thread::{
    Ending, ItemKind, MAX_THREAD_TITLE, MAX_TOOL_RESULT, ThreadChange, ThreadEvent,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadInfo {
    pub thread: Uuid,
    pub workspace: String,
    /// Empty until someone names it.
    pub title: String,
    pub cwd: GitPath,
    pub created_at_ms: i64,
    /// `idle` or `working`.
    pub phase: String,
    /// Why it is in that phase: how its last turn ended, for example.
    pub reason: String,
    /// The number of its last event.
    pub last: u64,
    /// What it takes from the quota.
    pub bytes: u64,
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
