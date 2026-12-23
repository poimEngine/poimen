//! Project files for local clients. Paths and pages work as in `git`: base64
//! bytes, relative to a root that the daemon names with its own ID.
use super::git::{GitPage, GitPath};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A longer file is cut here and has no version, so it cannot be saved.
pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const FILE_PAGE_BYTES: usize = 32 * 1024;
pub const MAX_QUERY_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Directory,
    /// Listed but never followed.
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileEntry {
    /// The name inside the listed directory.
    pub name: GitPath,
    pub kind: FileKind,
    pub size: u64,
    pub ignored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileList {
    pub root: Uuid,
    pub entries: Vec<FileEntry>,
    /// Git answered, so `ignored` can be trusted. False outside a repository.
    pub ignored_known: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileMatches {
    pub root: Uuid,
    /// Relative to the root.
    pub paths: Vec<GitPath>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileContent {
    pub root: Uuid,
    pub size: u64,
    /// SHA-256 of the whole file. Absent when it was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// It has NUL bytes. `data` still carries them.
    pub binary: bool,
    pub truncated: bool,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FileSaved {
    pub root: Uuid,
    /// The version of the saved file. Absent while more parts are expected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Where the next part goes. Absent once the file is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<GitPage>,
}

impl FileContent {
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
