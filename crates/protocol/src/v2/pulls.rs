//! Pull requests prepared from a worktree. The daemon talks to the provider
//! through the user's own `gh`, and never sees or stores a token.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Characters, as the provider counts them.
pub const MAX_PULL_TITLE: usize = 256;
/// Bytes. A draft must fit one frame even with every line break escaped.
pub const MAX_PULL_DESCRIPTION: usize = 16 * 1024;
/// Commits listed in a draft. `commits_total` counts all of them.
pub const MAX_PULL_COMMITS: usize = 30;
/// The only variables a client can hand to `gh`. No token is among them.
pub const PULL_ENV: [&str; 4] = [
    "PATH",
    "SSH_AUTH_SOCK",
    "GH_CONFIG_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RepoProvider {
    Github,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RepoLinkKind {
    PullRequest,
    Issue,
}

/// A pull request or an issue, whatever provider hosts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RepoLink {
    pub provider: RepoProvider,
    pub host: String,
    /// `owner/name`.
    pub repository: String,
    pub kind: RepoLinkKind,
    pub number: u64,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PullCommit {
    pub commit: String,
    pub subject: String,
}

/// What publishing this branch would send. Nothing has been sent yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PullDraft {
    pub worktree: Uuid,
    /// Digest of everything below, except `proposed_by`, `uncommitted` and
    /// `links`.
    pub version: String,
    pub remote: String,
    pub host: String,
    /// `owner/name`.
    pub repository: String,
    pub branch: String,
    pub base: String,
    pub head: String,
    /// Newest first, against the base as this clone last fetched it.
    pub commits: Vec<PullCommit>,
    pub commits_total: u32,
    pub title: String,
    pub description: String,
    /// The panel whose agent proposed the text, or `operator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_by: Option<String>,
    /// The open pull request of this branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<RepoLink>,
    /// The worktree has changes that no commit includes.
    pub uncommitted: bool,
    pub links: Vec<RepoLink>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PullPublicationPhase {
    Running,
    /// The branch is pushed and `link` is its open pull request.
    Published,
    /// Refused. The branch may already be pushed.
    Failed,
    /// Stopped before asking for the pull request. The branch may be pushed.
    Cancelled,
    /// The pull request may exist. Prepare again to find out.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PullPublication {
    pub request_id: Uuid,
    pub phase: PullPublicationPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<RepoLink>,
    /// This request opened it. Otherwise its text was left as it was.
    pub created: bool,
    /// The end of what Git, its hooks or the provider said. Lost when the
    /// daemon restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}
