//! Additive, negotiated commands for locally authenticated agents.
use serde::{Deserialize, Serialize};

pub const EVIDENCE: &str = "agent_evidence_v1";
pub const COORDINATION: &str = "agent_coordination_v1";

/// Only an operator may supply an initial policy. Children receive the daemon's intersection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPolicy {
    pub name: String,
    pub role: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub worktree_path: Option<String>,
    pub can_spawn: bool,
    pub read_only: bool,
    pub permission_ceiling: String,
    /// The id of the registered account its process runs with (#474).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Coordination {
    /// Identify the authenticated agent, its workspace and its role.
    Identity {},
    /// List agents and their process states in this workspace.
    List {},
    /// Inspect local delegation limits and remaining slots.
    Capacity {},
    /// Inspect connected mesh machines, reachability, available memory, and local offered quotas.
    Fleet {},
    /// Send a direct brief, question or update to a workspace peer.
    Send {
        target: String,
        kind: String,
        payload: String,
    },
    /// Read one page of messages. Continue with the returned cursor.
    Inbox {
        #[serde(default)]
        unread: bool,
        cursor: Option<String>,
    },
    /// Acknowledge one processed inbox message.
    Ack { message_id: String },
    /// Ask the daemon to start a named child with a configured role (locally or on a remote mesh peer).
    Delegate {
        name: String,
        role: String,
        task: String,
        /// Optional remote peer machine ID (or unique prefix >= 4 hex chars). Omit for local delegation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        /// Optional memory budget in MiB when delegating remotely (defaults to 256 MiB).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory_mib: Option<u64>,
    },
    /// Query a delegated remote assignment's live status and recover verified SHA-256 results once finished.
    RemoteStatus { assignment_uid: String },
    /// Request cancellation (`cancel_pending`) of a delegated remote assignment and stop the remote session.
    RemoteCancel {
        assignment_uid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Publish a result under a unique key for one recipient.
    Deliver {
        target: String,
        key: String,
        payload: String,
    },
    /// Register a result dependency and wait up to 3000 ms for delivery.
    Wait {
        target: String,
        key: String,
        #[serde(default)]
        timeout_ms: u32,
    },
    /// Submit evidence with SHA-256 of the exact UTF-8 payload (lowercase hex).
    Submit {
        target: String,
        key: String,
        input_revision: String,
        /// text, json (object), or table/v1 (timings in ms).
        format: String,
        sha256: String,
        payload: String,
    },
    /// Expect verified evidence from one peer and input revision. Wait up to 3000 ms.
    Expect {
        target: String,
        key: String,
        input_revision: String,
        /// text, json (object), or table/v1 (timings in ms).
        format: String,
        #[serde(default)]
        timeout_ms: u32,
    },
    /// Read a result from a specific peer without registering a wait.
    Read { target: String, key: String },
    /// List this agent's dependencies.
    Waits {},
    /// Cancel this agent's pending dependency.
    Cancel { wait_id: String },
}

impl Coordination {
    pub fn requires_evidence(&self) -> bool {
        matches!(self, Self::Submit { .. } | Self::Expect { .. })
    }
}
