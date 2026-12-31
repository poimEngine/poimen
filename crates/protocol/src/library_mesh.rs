//! Version 1 of immutable flow replication on the authenticated mesh RPC stream.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CAPABILITY: &str = "library_mesh_v1";
pub const PAGE: usize = 32;
pub const MAX_REVISIONS: usize = 8192;
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
pub use crate::v2::artifacts::{ARTIFACT_CHUNK_BYTES as CHUNK, ArtifactChunk};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum Scope {
    User,
    Project(String),
}

impl Scope {
    pub fn key(&self) -> Result<String, &'static str> {
        match self {
            Self::User => Ok("user".into()),
            Self::Project(id) if valid_name(id) => Ok(format!("project/{id}")),
            _ => Err("invalid project id"),
        }
    }

    pub fn parse(key: &str) -> Result<Self, &'static str> {
        if key == "user" {
            return Ok(Self::User);
        }
        let scope = Self::Project(
            key.strip_prefix("project/")
                .ok_or("expected user or project/ID")?
                .into(),
        );
        scope.key()?;
        Ok(scope)
    }
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub fn digest_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rights {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
    pub remote_account: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

pub fn revision_id(s: &str) -> bool {
    Uuid::parse_str(s).is_ok_and(|id| !id.is_nil() && id.to_string() == s)
}

/// The wire identity and source digest match the local library entry. Tombstones
/// reference the retained prior source so either side can be restored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub pattern: Uuid,
    pub name: String,
    pub parents: Vec<String>,
    pub blob: String,
    pub format: Format,
    pub deleted: bool,
    pub tags: Vec<String>,
    pub size: u32,
}

impl Revision {
    pub fn bounded(&self) -> bool {
        !self.pattern.is_nil()
            && valid_name(&self.name)
            && self.parents.len() <= 2
            && self.parents.iter().all(|id| revision_id(id))
            && self.parents.windows(2).all(|p| p[0] < p[1])
            && digest_id(&self.blob)
            && self.tags.len() <= 8
            && self.tags.iter().all(|tag| valid_name(tag))
            && (1..=poimen_domain::flow::MAX_DOCUMENT_BYTES).contains(&(self.size as usize))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub revision: Revision,
    pub head: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Transfer {
    /// Ordered by insertion. Parents always precede their children.
    Page {
        after: u64,
        heads_only: bool,
    },
    Metadata {
        id: String,
    },
    Chunk {
        id: String,
        offset: u32,
    },
    Offer {
        id: String,
        revision: Revision,
    },
    Append {
        id: String,
        offset: u32,
        data: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PeerRequest {
    Discover { after: String },
    Transfer { scope: Scope, action: Transfer },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Bind {
        scope: Scope,
        root: String,
    },
    Grant {
        peer: String,
        scope: Scope,
        rights: Rights,
    },
    Grants {
        peer: String,
        scope: Scope,
    },
    Status {
        peer: String,
        scope: Scope,
    },
    Local {
        request: PeerRequest,
    },
    Review {
        scope: Scope,
        left: String,
        right: String,
    },
    Remote {
        peer: String,
        request: PeerRequest,
    },
    /// Local authoring uses compare-and-swap at commit, including for a merge.
    Save {
        scope: Scope,
        id: String,
        revision: Revision,
    },
    SaveChunk {
        scope: Scope,
        id: String,
        offset: u32,
        data: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    Review {
        left: Box<Entry>,
        right: Box<Entry>,
    },
    Metadata {
        entry: Entry,
    },
    Parents {
        missing: Vec<String>,
    },
    Grants {
        rights: Rights,
    },
    Status {
        status: String,
    },
    Libraries {
        scopes: Vec<Scope>,
    },
    Page {
        entries: Vec<Entry>,
        next: Option<u64>,
    },
    Chunk {
        offset: u32,
        data: String,
    },
    /// None means the validated revision and head update have committed.
    Receipt {
        offset: Option<u32>,
    },
}

/// Local project roots and account identifiers are excluded from the run reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct NodeRef {
    pub scope: Scope,
    pub revision: String,
    pub node: String,
}
