//! Delegated artifact manifests and resumable 32 KiB chunks (P17, #162, A17/A27).
//!
//! Destination machines pull only explicitly authorized input files declared in a signed/verified
//! manifest, in binary blocks up to [`ARTIFACT_CHUNK_BYTES`] (32 KiB before base64) so every
//! complete JSON frame stays strictly below the 64 KiB protocol frame limit.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum binary payload bytes per transfer chunk (32 KiB before base64, A27).
pub const ARTIFACT_CHUNK_BYTES: usize = 32 * 1024;
/// Default per-user artifact staging quota (2 GiB, A27).
pub const DEFAULT_ARTIFACT_QUOTA_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Input,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactEntry {
    /// Relative UTF-8 path inside the attempt root (never absolute, no `..`, no symlinks).
    pub path: String,
    pub size: u64,
    /// Lowercase hex SHA-256 of the file's bytes.
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactManifest {
    pub artifact_uid: Uuid,
    pub producer: String,
    pub run_uid: Uuid,
    pub attempt_uid: Uuid,
    pub input_revision: String,
    /// Sum of `entries[i].size`.
    pub size: u64,
    /// Lowercase hex SHA-256 over the canonical sorted entry list (`path`, `size`, `sha256`).
    pub sha256: String,
    pub kind: ArtifactKind,
    /// Destination machine authorized to pull these entries.
    pub target: String,
    /// Expiration timestamp in UTC milliseconds.
    pub expires_at: i64,
    pub entries: Vec<ArtifactEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactChunk {
    pub artifact_uid: Uuid,
    pub path: String,
    pub offset: u64,
    pub total_size: u64,
    /// Standard base64-encoded binary slice (at most [`ARTIFACT_CHUNK_BYTES`] decoded bytes).
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
    pub eof: bool,
}

impl ArtifactChunk {
    pub fn encode(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    pub fn decode(data: &str) -> Option<Vec<u8>> {
        STANDARD.decode(data).ok()
    }

    pub fn bytes(&self) -> Option<Vec<u8>> {
        Self::decode(&self.data)
    }
}
