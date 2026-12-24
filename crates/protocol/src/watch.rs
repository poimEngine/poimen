//! Internal resource stream. These payloads aren't negotiated on the v1 socket.
use poimen_domain::{resource::Resource, thread::THREAD_MARK};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub origin: String,
    pub principal: String,
    pub permission_epoch: u64,
    pub workspace: String,
    pub kind: Option<String>,
    pub target: Option<String>,
    pub phase: Option<String>,
    /// Whether conversations are visible. Only the operator's are.
    #[serde(skip)]
    pub threads: bool,
}

/// The projection of the terminals of this machine. A scope has to name this kind to see it:
/// "every kind" leaves it out, for local readers and for other machines.
pub const SESSION_KIND: &str = "Session";

impl Scope {
    pub fn includes(&self, item: &Resource) -> bool {
        item.owner_machine == self.origin
            && item.workspace == self.workspace
            && (self.threads || !item.spec.contains_key(THREAD_MARK))
            && match &self.kind {
                Some(kind) => kind == &item.kind,
                None => item.kind != SESSION_KIND,
            }
            && self.phase.as_ref().is_none_or(|p| p == &item.status.phase)
            && self.target.as_ref().is_none_or(|t| {
                item.spec.get("target").and_then(|v| v.as_str()) == Some(t.as_str())
            })
    }
}

/// A continuation is only valid on the current reader. Only the last page
/// supplies a resumable cursor.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub items: Vec<Resource>,
    pub next: Next,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Next {
    Continue(String),
    Watch(String),
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Serialize, Deserialize)]
pub struct Frame {
    pub cursor: String,
    pub change: Change,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    Added { resource: Resource },
    Modified { resource: Resource },
    Deleted { uid: String, resource_version: u64 },
    Bookmark,
    Heartbeat,
}
