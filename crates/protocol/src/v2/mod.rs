//! Authenticated local resource control. The v1 session and holder APIs
//! continue to use their existing negotiations and their own connections.
use crate::watch::{Frame, Page};
pub use poimen_domain::{
    lifecycle::{Dependency, Node, Plan},
    resource::Resource,
};
use serde::{Deserialize, Serialize};
pub use uuid::Uuid;

pub const VERSIONS: &[u32] = &[2, 1];
pub const CAPABILITIES: &[&str] = &[
    "list_resources",
    "get_resource",
    "watch",
    "cancel_watch",
    "apply",
    "cancel",
    crate::RESOLVE_PANE,
];
pub const MAX_WAIT_MS: u32 = 15_000;
pub const MAX_DEADLINE_MS: u64 = 60_000;
// Allow space for the outer response ID, variant and payload key.
pub const ENVELOPE_BUDGET: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Selector {
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: u64,
    /// Absolute CLOCK_MONOTONIC milliseconds on the local host.
    pub deadline_ms: u64,
    pub operation: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    ListResources {
        selector: Selector,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation: Option<String>,
    },
    GetResource {
        workspace: String,
        uid: Uuid,
    },
    Watch {
        selector: Selector,
        cursor: String,
        watch_id: Uuid,
        wait_ms: u32,
    },
    CancelWatch {
        workspace: String,
        watch_id: Uuid,
    },
    /// Submit an immutable graph. Process observations remain internal.
    Apply {
        workspace: String,
        request_id: Uuid,
        plan: Plan,
    },
    Cancel {
        workspace: String,
        request_id: Uuid,
        run_uid: Uuid,
        expected_version: u64,
    },
    ResolvePane {
        pane: String,
    },
}

impl Operation {
    pub fn capability(&self) -> &'static str {
        match self {
            Self::ListResources { .. } => "list_resources",
            Self::GetResource { .. } => "get_resource",
            Self::Watch { .. } => "watch",
            Self::CancelWatch { .. } => "cancel_watch",
            Self::Apply { .. } => "apply",
            Self::Cancel { .. } => "cancel",
            Self::ResolvePane { .. } => crate::RESOLVE_PANE,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Response {
    pub id: u64,
    pub result: Reply,
}

#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Resources {
        page: Page,
    },
    Resource {
        resource: Resource,
    },
    Watched {
        frame: Option<Frame>,
    },
    WatchCancelled {
        found: bool,
    },
    Committed {
        uid: Uuid,
        resource_version: u64,
        generation: u64,
    },
    Panel {
        pane: String,
        session: String,
        tab: String,
        workspace: String,
        machine: String,
    },
    Error {
        code: String,
        message: String,
    },
}

impl Selector {
    pub fn matches(&self, item: &Resource) -> bool {
        self.workspace == item.workspace
            && self.kind.as_ref().is_none_or(|k| k == &item.kind)
            && self.phase.as_ref().is_none_or(|p| p == &item.status.phase)
            && self.target.as_ref().is_none_or(|t| {
                item.spec.get("target").and_then(|v| v.as_str()) == Some(t.as_str())
            })
    }
}
