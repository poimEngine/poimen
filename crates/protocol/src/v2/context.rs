//! Operator controls and negotiated context v1. Content only crosses the mesh in
//! authenticated artifact chunks. A digest identifies bytes, never authority.
use super::artifacts::ArtifactEntry;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VERSION: u32 = 1;
pub const MAX_ITEMS: usize = 32;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TTL_MS: i64 = 3_600_000;

/// A terminal excerpt is explicitly pasted, never scraped from a holder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub turn: Uuid,
    pub objective: String,
    /// Full authenticated peer ID.
    pub machine: String,
    /// Exact configured vendor profile on the destination.
    pub provider: String,
    pub role: String,
    pub ttl_ms: i64,
    #[serde(default)]
    pub decisions: Vec<String>,
    /// Exact user/assistant ItemText event sequences.
    #[serde(default)]
    pub messages: Vec<u64>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<Uuid>,
    pub terminal_excerpt: Option<String>,
    /// Selected paths that are only pulled on an explicit later request.
    #[serde(default)]
    pub deferred: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Preview {
        selection: Box<Selection>,
    },
    ApproveLibrary {
        attempt: Uuid,
        confirm: String,
        node: crate::library_mesh::NodeRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when_busy: Option<String>,
    },
    Approve {
        attempt: Uuid,
        confirm: String,
    },
    Status {
        attempt: Uuid,
    },
    Fetch {
        attempt: Uuid,
        path: String,
    },
    Revoke {
        attempt: Uuid,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub version: u32,
    pub assignment: Uuid,
    pub attempt: Uuid,
    pub origin: String,
    pub machine: String,
    pub workspace: String,
    pub thread: Uuid,
    pub turn: Uuid,
    pub revision: u64,
    pub provider: String,
    pub role: String,
    pub expires_ms: i64,
    pub manifest_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub commit: Option<String>,
    pub worktree: Option<String>,
    pub dirty: Vec<String>,
    pub entries: Vec<ArtifactEntry>,
    pub deferred: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub scope: Scope,
    pub manifest: Manifest,
    pub state: String,
    pub confirm: Option<String>,
    pub transferred_bytes: u64,
    pub result: Option<String>,
}
