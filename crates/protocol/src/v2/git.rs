//! Git observation for local clients. Paths are bytes, never rendered text,
//! and every read after `git_open` names a worktree by the daemon's own ID.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Raw diff bytes in one page. Base64 and the envelope still fit one frame.
pub const DIFF_PAGE_BYTES: usize = 32 * 1024;
/// Upper bound for one diff, whatever `max_bytes` asks for.
pub const MAX_DIFF_BYTES: u32 = 4 * 1024 * 1024;

/// A Unix path in standard base64. Git does not require UTF-8 names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct GitPath(String);

impl GitPath {
    pub fn new(bytes: &[u8]) -> Self {
        Self(STANDARD.encode(bytes))
    }
    /// `None` when a peer sent something that is not base64.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        STANDARD.decode(&self.0).ok()
    }
    pub fn encoded_len(&self) -> usize {
        self.0.len()
    }
}

/// Commit messages travel in one frame together with the environment.
pub const MAX_COMMIT_MESSAGE: usize = 16 * 1024;
/// The only variables a client can hand to a commit, its hooks and its signing.
pub const COMMIT_ENV: [&str; 7] = [
    "PATH",
    "GPG_TTY",
    "SSH_AUTH_SOCK",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GitCommitPhase {
    Running,
    Committed,
    /// Git or a hook refused. HEAD did not move.
    Failed,
    Cancelled,
    /// The commit was interrupted and may exist. Read HEAD before trying again.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GitCommitState {
    pub request_id: Uuid,
    pub phase: GitCommitPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The end of what Git and its hooks wrote. Lost when the daemon restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// Continue a snapshot held by this connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct GitPage {
    pub snapshot: Uuid,
    pub offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GitSection {
    Conflicts,
    Staged,
    Unstaged,
    Untracked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GitWorktree {
    pub worktree: Uuid,
    pub repository: String,
    pub path: GitPath,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GitEntry {
    pub path: GitPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<GitPath>,
    pub section: GitSection,
    /// `!` conflict, `U` untracked, otherwise Git's own letter.
    pub letter: char,
    /// Known for untracked files only. A tracked binary shows up in its diff.
    pub binary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GitStatus {
    pub worktree: Uuid,
    pub branch: String,
    pub detached: bool,
    /// Digest of HEAD and the index, read before the status itself.
    pub version: String,
    /// The worktree has more changes than the daemon reports.
    pub truncated: bool,
    pub entries: Vec<GitEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GitDiff {
    pub worktree: Uuid,
    /// No text to show. `data` is empty.
    pub binary: bool,
    /// The diff is longer than the requested limit.
    pub truncated: bool,
    /// Base64. An untracked file is sent as its content.
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

impl GitDiff {
    pub fn encode(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }
    pub fn bytes(&self) -> Option<Vec<u8>> {
        STANDARD.decode(&self.data).ok()
    }
}
