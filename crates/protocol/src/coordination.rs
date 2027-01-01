//! Additive, negotiated commands for locally authenticated agents.
use poimen_domain::topology::WorkspaceId;
use serde::{Deserialize, Serialize};

pub const EVIDENCE: &str = "agent_evidence_v1";
pub const COORDINATION: &str = "agent_coordination_v1";

mod workspace_id {
    use super::WorkspaceId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &WorkspaceId, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<WorkspaceId, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(|e| D::Error::custom(format!("invalid workspace id ({e})")))
    }
}

mod opt_workspace_id {
    use super::WorkspaceId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &Option<WorkspaceId>, s: S) -> Result<S::Ok, S::Error> {
        match id {
            Some(v) => s.collect_str(v),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<WorkspaceId>, D::Error> {
        match Option::<String>::deserialize(d)? {
            Some(raw) => raw
                .parse()
                .map(Some)
                .map_err(|e| D::Error::custom(format!("invalid workspace id ({e})"))),
            None => Ok(None),
        }
    }
}

fn default_partitions() -> u32 {
    1
}

/// Operator/CLI actions over the durable partitioned topic bus (#551).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum TopicAction {
    List {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    Create {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default = "default_partitions")]
        partitions: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_messages: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default)]
        owner_only: bool,
    },
    Publish {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        payload: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_uid: Option<String>,
    },
    Subscribe {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        consumer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
    },
    Tail {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partition: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Replay {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partition: Option<u32>,
        #[serde(default)]
        from_offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Groups {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
}

impl TopicAction {
    pub fn workspace(&self) -> Option<WorkspaceId> {
        match self {
            Self::List { workspace, .. } => *workspace,
            Self::Create { workspace, .. }
            | Self::Publish { workspace, .. }
            | Self::Subscribe { workspace, .. }
            | Self::Tail { workspace, .. }
            | Self::Replay { workspace, .. }
            | Self::Groups { workspace, .. } => Some(*workspace),
        }
    }
}

/// Operator/CLI actions over Flow v2 event-driven pattern runs (#554).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EventRunAction {
    Start {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        pattern_name: String,
        flow_json: String,
        goal: String,
        cwd: String,
        #[serde(default)]
        confirm: bool,
        #[serde(default)]
        no_worktree: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reviewed_binding: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_override: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_uid: Option<String>,
    },
    List {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
    },
    Graph {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
        offset: u32,
    },
    Evidence {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
        agent_name: String,
    },
    Observe {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
        after: u64,
    },
    Status {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
    },
    Pause {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
    },
    Resume {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
    },
    Stop {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        run_uid: String,
    },
}

impl EventRunAction {
    pub fn workspace(&self) -> Option<WorkspaceId> {
        match self {
            Self::List { workspace } => *workspace,
            Self::Start { workspace, .. }
            | Self::Graph { workspace, .. }
            | Self::Evidence { workspace, .. }
            | Self::Observe { workspace, .. }
            | Self::Status { workspace, .. }
            | Self::Pause { workspace, .. }
            | Self::Resume { workspace, .. }
            | Self::Stop { workspace, .. } => Some(*workspace),
        }
    }
}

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
    /// List partitioned topics visible in this workspace or run.
    TopicList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Create a partitioned topic in this workspace or run with an optional max_messages cap.
    TopicCreate {
        topic: String,
        #[serde(default = "default_partitions")]
        partitions: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_messages: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Publish a message to a topic partition (keyed or persistent round-robin) and wake idle subscribers.
    TopicPublish {
        topic: String,
        payload: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_uid: Option<String>,
    },
    /// Join a consumer group on a topic (inherits existing group if omitted) and receive assigned partitions.
    TopicSubscribe {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Poll uncommitted messages from this agent's leased partitions on a topic.
    TopicPoll {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partition: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Acknowledge a processed partition offset fenced by this agent's active lease generation.
    TopicAck {
        topic: String,
        partition: u32,
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Read-only historical replay from a topic starting at from_offset without changing group offsets.
    TopicReplay {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partition: Option<u32>,
        #[serde(default)]
        from_offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Inspect consumer groups, partition leases, and lag for a topic.
    TopicGroups {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_uid: Option<String>,
    },
    /// Run a verification command under Poimen's validation limits; returns PASSED or FAILED strictly by exit code with trimmed real output.
    RunChecks {
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_output_bytes: Option<u32>,
    },
    /// Explicitly declare that this agent is blocked; transitions its event pattern run to `stalled` with this reason.
    ReportBlocked {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<String>,
    },
    /// Return this agent's active pattern task context: goal, topology, topics, consumer group, and persona.
    TaskContext {},
    /// Finish the event run after verifying the goal. Only the coordinator may report completion.
    ReportDone { summary: String },
    /// List workspace backlog tasks (read-only).
    TaskList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_archived: Option<bool>,
    },
    /// Show full details of one workspace backlog task including criteria, subtasks, and links (read-only).
    TaskShow { task_id: String },
    /// Update a workspace backlog task (criteria checkboxes, subtasks, PR link, or status). Requires a non-read-only role with ceiling above `deny`.
    TaskUpdate {
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_criteria: Option<Vec<u32>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uncheck_criteria: Option<Vec<u32>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add_subtasks: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        toggle_subtasks: Option<Vec<u32>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_pr: Option<String>,
    },
}

impl Coordination {
    pub fn requires_evidence(&self) -> bool {
        matches!(self, Self::Submit { .. } | Self::Expect { .. })
    }
}

/// Operator/CLI/TUI actions over the persistent workspace backlog (#555).
/// Independent from the `:tasks` process/validation monitor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskAction {
    /// Select the library name to resolve when opening Patterns Studio for this task.
    SelectPattern {
        id: String,
        name: String,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default)]
        include_archived: bool,
    },
    Show {
        id: String,
    },
    Create {
        title: String,
        #[serde(default)]
        spec: String,
        #[serde(default)]
        criteria: Vec<String>,
        #[serde(default)]
        subtasks: Vec<String>,
        #[serde(default)]
        thread_uids: Vec<String>,
        #[serde(default)]
        pr_links: Vec<String>,
    },
    Edit {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spec: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<Vec<String>>,
        #[serde(default)]
        check_criteria: Vec<u32>,
        #[serde(default)]
        uncheck_criteria: Vec<u32>,
        #[serde(default)]
        add_subtasks: Vec<String>,
        #[serde(default)]
        toggle_subtasks: Vec<u32>,
        #[serde(default)]
        remove_subtasks: Vec<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default)]
        link_threads: Vec<String>,
        #[serde(default)]
        link_prs: Vec<String>,
    },
    Archive {
        id: String,
        archived: bool,
    },
    Delete {
        id: String,
    },
    Import {
        issue_url: String,
    },
}
