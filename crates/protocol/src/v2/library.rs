//! Immutable flow revisions and optimistic, scoped local library operations.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const GALLERY_CAPABILITY: &str = "flow_gallery";
pub const CAPABILITY: &str = "flow_library";
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LaunchOptions {
    #[serde(default)]
    pub no_worktree: bool,
    #[serde(default)]
    pub command_override: Option<String>,
}

/// Small enough for JSON escaping inside a 64 KiB control frame.
pub const CHUNK_BYTES: usize = 4096;
pub const MAX_PAGE: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    User,
    Bundled,
    Project { root: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Toml,
    Json,
}
impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::Json => "json",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: Uuid,
    pub revision: Uuid,
    pub parent: Option<Uuid>,
    pub name: String,
    pub format: Format,
    pub digest: String,
    pub length: u32,
    pub deleted: bool,
    pub sequence: u64,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GalleryEntry {
    pub entry: Entry,
    pub event_driven: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Edit {
    /// None for a new pattern. Updates require both fields.
    pub id: Option<Uuid>,
    pub base: Option<Uuid>,
    pub name: String,
    pub format: Format,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Lookup {
        name: String,
    },
    /// Current heads in Studio order. A page never contains document bodies.
    Gallery {
        query: String,
        offset: u32,
        anchor: Option<String>,
    },
    List {
        query: String,
        cursor: Option<Cursor>,
        limit: u8,
        #[serde(default)]
        deleted: bool,
    },
    Open {
        id: Uuid,
        revision: Option<Uuid>,
        offset: u32,
    },
    /// Uploads are connection-local. A new Begin discards the previous upload.
    Begin {
        edit: Edit,
    },
    Append {
        upload: Uuid,
        offset: u32,
        text: String,
    },
    Save {
        upload: Uuid,
    },
    Rename {
        id: Uuid,
        base: Uuid,
        name: String,
    },
    Duplicate {
        id: Uuid,
        revision: Uuid,
        name: String,
    },
    Delete {
        id: Uuid,
        base: Uuid,
    },
    Restore {
        id: Uuid,
        base: Uuid,
        revision: Uuid,
    },
    Changes {
        after: u64,
        limit: u8,
    },
    Review {
        #[serde(default)]
        options: LaunchOptions,
        id: Uuid,
        revision: Uuid,
        cwd: String,
        input_revision: String,
        goal: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_uid: Option<String>,
    },
    Start {
        #[serde(default)]
        options: LaunchOptions,
        id: Uuid,
        revision: Uuid,
        request_id: Uuid,
        cwd: String,
        input_revision: String,
        goal: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding_fingerprint: Option<String>,
    },
    Refresh,
    SetLimits {
        history_days: u32,
        max_bytes: u64,
    },
    Storage,
    Collect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub snapshot: u64,
    pub after: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Answer {
    Head {
        entry: Entry,
    },
    Gallery {
        rows: Vec<GalleryEntry>,
        total: u32,
        position: Option<u32>,
        snapshot: u64,
    },
    Page {
        entries: Vec<Entry>,
        next: Option<Cursor>,
        snapshot: u64,
    },
    Content {
        entry: Entry,
        offset: u32,
        text: String,
        next: Option<u32>,
    },
    Upload {
        upload: Uuid,
        offset: u32,
    },
    Saved {
        entry: Entry,
    },
    Changes {
        entries: Vec<Entry>,
        cursor: u64,
        more: bool,
    },
    Review {
        fingerprint: String,
        details: Vec<String>,
    },
    BindingReview {
        id: Uuid,
        revision: Uuid,
        plan: serde_json::Value,
    },
    Started {
        uid: Uuid,
        resource_version: u64,
        generation: u64,
    },
    Refreshed {
        files: usize,
    },
    Storage {
        occupied_bytes: u64,
        reclaimable_bytes: u64,
        reclaimed_bytes: u64,
        oldest_cursor: u64,
    },
}
