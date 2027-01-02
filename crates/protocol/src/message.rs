use poimen_domain::session::{ExitStatus, SessionId, State};
use poimen_domain::topology::{MachineId, PaneId, TabId, WorkspaceId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod session_id {
    use super::SessionId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &SessionId, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SessionId, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(|e: poimen_domain::session::ParseIdError| {
                D::Error::custom(format!("invalid session id {:?}", e.0))
            })
    }
}

macro_rules! string_id_serde {
    ($mod_name:ident, $opt_mod_name:ident, $ty:ident, $label:expr) => {
        mod $mod_name {
            use super::$ty;
            use serde::{Deserialize, Deserializer, Serializer, de::Error};

            pub fn serialize<S: Serializer>(id: &$ty, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(id)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(|e| D::Error::custom(format!("invalid {} ({e})", $label)))
            }
        }

        #[allow(dead_code)]
        mod $opt_mod_name {
            use super::$ty;
            use serde::{Deserialize, Deserializer, Serializer, de::Error};

            pub fn serialize<S: Serializer>(id: &Option<$ty>, s: S) -> Result<S::Ok, S::Error> {
                match id {
                    Some(v) => s.collect_str(v),
                    None => s.serialize_none(),
                }
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<$ty>, D::Error> {
                match Option::<String>::deserialize(d)? {
                    Some(raw) => raw
                        .parse()
                        .map(Some)
                        .map_err(|e| D::Error::custom(format!("invalid {} ({e})", $label))),
                    None => Ok(None),
                }
            }
        }
    };
}

string_id_serde!(machine_id, opt_machine_id, MachineId, "machine id");
string_id_serde!(workspace_id, opt_workspace_id, WorkspaceId, "workspace id");
string_id_serde!(tab_id, opt_tab_id, TabId, "tab id");
string_id_serde!(pane_id, opt_pane_id, PaneId, "pane id");

/// Exclusive lower bound and inclusive high watermark in numeric ID order.
/// The watermark excludes concurrent appends. Authorization is checked on every page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageCursor {
    pub after: u64,
    pub through: u64,
}

pub const CLOSE_EMPTY: &str = "close_empty_v1";

/// A workspace root (no tab) or one of its tabs. A row is independent of panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TopologyEntry {
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_tab_id")]
    pub tab: Option<TabId>,
}

/// Exclusive lower bound plus the allocation limits observed on the first page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopologyCursor {
    pub last: TopologyEntry,
    pub next_workspace: u64,
    pub next_tab: u64,
}

/// Client to daemon. `id` is chosen by the client and echoed in the response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub body: RequestBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestBody {
    Backlog {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        action: Box<crate::coordination::TaskAction>,
    },
    CapacityTask {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        action: Box<crate::capacity::TaskAction>,
    },
    Coordinate {
        action: crate::coordination::Coordination,
    },
    Topic {
        action: crate::coordination::TopicAction,
    },
    EventRun {
        action: crate::coordination::EventRunAction,
    },
    CreateAgent {
        policy: Box<crate::coordination::AgentPolicy>,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        #[serde(default, with = "opt_workspace_id")]
        workspace: Option<WorkspaceId>,
        #[serde(default, with = "opt_tab_id")]
        tab: Option<TabId>,
        #[serde(default)]
        extra_env: BTreeMap<String, String>,
    },
    /// First message on a connection: the protocol versions the client speaks.
    Hello {
        versions: Vec<u32>,
    },
    Create {
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_tab_id")]
        tab: Option<TabId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        extra_env: BTreeMap<String, String>,
    },
    List,
    ListAfter {
        cursor: PageCursor,
    },
    /// Diagnostic worker admission on an empty synthetic host, in MiB.
    PolicyProbe {
        estimate_mib: u32,
        budget_mib: u32,
    },
    /// Memory of this machine and of each session, as admission counts it. Reserves nothing.
    Resources,
    /// Available when the authenticated hello advertises RESOLVE_PANE.
    ResolvePane {
        #[serde(with = "pane_id")]
        pane: PaneId,
    },
    Inspect {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Attach {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Detach {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    /// The user looked at this session: every client stops counting it as unseen (#71).
    MarkSeen {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Stop {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    GrantAccess {
        #[serde(with = "session_id")]
        session: SessionId,
        actor: String,
        role: AccessRoleInfo,
    },
    RevokeAccess {
        #[serde(with = "session_id")]
        session: SessionId,
        grant_id: String,
    },
    ListAccess {
        #[serde(with = "session_id")]
        session: SessionId,
    },
    /// Let a remote machine observe a workspace, optionally only some resource kinds (none means all).
    /// Operator only: never allowed from inside a pane.
    PeerGrant {
        peer: String,
        workspace: String,
        kinds: Vec<String>,
    },
    /// Let a remote machine watch (`observe`) or watch and type in (`write`) the terminals of a
    /// workspace, or take that back with `None`. Separate from reading resources: a machine can have
    /// either or both. Operator only: never allowed from inside a pane.
    PeerTerminals {
        peer: String,
        workspace: String,
        access: Option<crate::terminal::Access>,
    },
    /// Let a remote machine tunnel to this machine's `sshd` (`allow`), or take that back. It is not
    /// tied to a workspace, and separate from reads and terminals. Operator only: never allowed
    /// from inside a pane.
    PeerSsh {
        peer: String,
        allow: bool,
    },
    /// Offer a remote machine a capacity quota on this host (P15a, #159), or withdraw it with
    /// `memory_mib = 0` and `max_sessions = 0`. Starts at zero by default and is independent of
    /// observation, terminal administration, SSH, and file access. Operator only.
    PeerQuota {
        peer: String,
        memory_mib: u64,
        max_sessions: u32,
    },
    /// Withdraw one workspace, or every workspace when `workspace` is `None`. Operator only.
    PeerRevoke {
        peer: String,
        workspace: Option<String>,
    },
    /// List what remote machines may observe. Operator only.
    PeerGrants {
        peer: Option<String>,
    },
    /// Start a network with this machine as its authority. Operator only.
    MeshCreate {
        network_id: String,
    },
    /// Make a one-use invitation for the machine with this id. Authority only.
    MeshInvite {
        member: String,
    },
    /// Join a network with an invitation made for this machine; wait up to `wait_ms` for the answer.
    MeshJoin {
        invitation: String,
        wait_ms: u32,
    },
    /// Remove a machine from the network for good. Authority only.
    MeshRemove {
        member: String,
    },
    /// The network this machine belongs to.
    MeshStatus,
    /// The other machines of the network: presence, how each is reached, how old the last signal is.
    MeshFleet,
    /// Make an open invitation and let machines that are not listed ask to join. Authority only.
    MeshPair,
    /// Requests to join that wait for a person. Authority only.
    MeshPending,
    /// Approve a request to join, by full ID@CODE, code or unambiguous ID prefix.
    MeshApprove {
        who: String,
    },
    /// Refuse a request to join, by full ID@CODE, code or unambiguous ID prefix.
    MeshDeny {
        who: String,
    },
    /// Ask for a one-use ticket to open a terminal on another machine. Operator only: never from a pane.
    TerminalTicket {
        peer: String,
    },
    /// The plugins of this machine, with what each one may do and why it is stopped. Operator only,
    /// like the rest of the plugin requests.
    PluginList,
    /// Approve exactly this version of a plugin, start it and turn it on in the user file.
    PluginEnable {
        plugin: String,
        fingerprint: String,
    },
    /// Stop a plugin, withdraw its approval and its notices, and turn it off in the user file.
    PluginDisable {
        plugin: String,
    },
    /// Read the files again and replace the process, if that version is approved.
    PluginReload {
        plugin: String,
    },
    /// The notices after this number, oldest first and a few at a time.
    PluginNotices {
        after: u64,
    },
    /// List configured worktree lifecycle scripts and their approval status for a repository.
    /// Operator only: never callable from an agent pane (P70 / #343).
    WorktreeScriptsList {
        cwd: String,
    },
    /// Approve the exact SHA-256 fingerprint of a worktree script (`setup`, `run`, or `cleanup`).
    WorktreeScriptApprove {
        cwd: String,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    /// Revoke operator approval for a worktree script (`setup`, `run`, or `cleanup`).
    WorktreeScriptRevoke {
        cwd: String,
        kind: String,
    },
    /// Run an operator-approved worktree script inside a normal managed session (subject to memory
    /// admission and full process-scope cleanup on close).
    WorktreeScriptRun {
        cwd: String,
        worktree: String,
        kind: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_tab_id")]
        tab: Option<TabId>,
    },
    /// Watch a linked pull request's CI checks and review comments for a thread (P72 / #345).
    /// Operator only: draft-only by default.
    PrFeedbackWatch {
        thread_uid: String,
        pr_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poll_interval_secs: Option<u64>,
    },
    /// Inspect PR feedback watch status, data age, and prepared drafts for a thread.
    PrFeedbackStatus {
        thread_uid: String,
    },
    /// Explicitly authorize or disable auto-send on one thread with a strict repetition limit.
    PrFeedbackSetAutoSend {
        thread_uid: String,
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_auto_sends: Option<u32>,
    },
    /// Poll the linked pull request via `gh` (respecting rate limits and stopping when closed).
    PrFeedbackPoll {
        thread_uid: String,
    },
    /// Explicitly send one prepared untrusted-data draft to the thread queue.
    PrFeedbackSendDraft {
        thread_uid: String,
        dedup_key: String,
    },
    /// Fetch an external issue and build a reviewable thread preview without starting an agent
    /// (P73 / #346). Operator only.
    IssuePreview {
        issue_url: String,
        role: String,
        worktree: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Create a thread from a reviewed issue preview. Requires the exact `reviewed_digest` and
    /// explicit `allow_duplicate` if a thread or PR already exists for that issue.
    IssueStartThread {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        issue_url: String,
        role: String,
        worktree: String,
        reviewed_digest: String,
        #[serde(default)]
        allow_duplicate: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        vendor: String,
    },
    /// Comment on, assign, or close an issue. Requires a separate explicit `confirm_token`.
    IssueMutate {
        issue_url: String,
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Send a structured message from one agent pane to another pane (or broadcast to workspace when `to` is `None`).
    SendMessage {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(with = "pane_id")]
        from: PaneId,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_pane_id")]
        to: Option<PaneId>,
        kind: MessageKindInfo,
        payload: String,
    },
    /// Read messages addressed to `pane` or broadcast to `workspace` in monotonic order.
    ReadMessages {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(with = "pane_id")]
        pane: PaneId,
        #[serde(default)]
        unread_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    ReadMessagesAfter {
        cursor: PageCursor,
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(with = "pane_id")]
        pane: PaneId,
        #[serde(default)]
        unread_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Mark a message as acknowledged by `pane`.
    AckMessage {
        message_id: String,
        #[serde(with = "pane_id")]
        pane: PaneId,
    },
    /// Register a durable wait relationship (`waiter` awaiting `awaited` panes).
    RegisterWait {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(with = "pane_id")]
        waiter: PaneId,
        awaited: Vec<String>,
        reason: String,
    },
    /// Resolve a durable wait with a verified outcome summary.
    ResolveWait {
        wait_id: String,
        summary: String,
    },
    /// Cancel a durable wait with an explicit reason.
    CancelWait {
        wait_id: String,
        reason: String,
    },
    /// List durable waits in `workspace`, optionally filtered by `waiter`.
    ListWaits {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_pane_id")]
        waiter: Option<PaneId>,
    },
    /// Register a unique per-workspace name for an agent running in a session/pane.
    RegisterAgent {
        name: String,
        #[serde(with = "session_id")]
        session: SessionId,
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
        #[serde(with = "pane_id")]
        pane: PaneId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
    },
    /// List registered named agents, optionally filtered by workspace.
    ListAgents {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_workspace_id"
        )]
        workspace: Option<WorkspaceId>,
    },
    /// Allocate a brand-new monotonic workspace (`w2`, `w3`, ...) in the daemon topology.
    CreateWorkspace,
    /// Retire an empty tab or workspace only if its tab IDs match the confirmed list.
    CloseEmpty {
        target: TopologyEntry,
        tabs: Vec<String>,
    },
    /// Set or clear (`label: None`) the display name of a workspace (`w1`), tab (`w1:t1`) or pane (`w1:p1`).
    SetLabel {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    ListLabels,
    ListTopology {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<TopologyCursor>,
    },
    /// Allocate a brand-new monotonic tab (`w1:t2`, ...) inside an existing workspace.
    CreateTab {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
    },
}

/// A probe never reserves resources or creates work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    Queue,
    Deny,
}

/// Daemon to client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(flatten)]
    pub body: ResponseBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseBody {
    Backlog {
        data: serde_json::Value,
    },
    CapacityTask {
        task: Box<crate::capacity::CapacityTask>,
    },
    Coordination {
        data: serde_json::Value,
    },
    Topic {
        data: serde_json::Value,
    },
    EventRun {
        data: serde_json::Value,
    },
    HelloOk {
        version: u32,
    },
    PolicyProbe {
        active: String,
        decision: PolicyDecision,
        reason: Option<String>,
    },
    Resources {
        machine: MachineMemory,
        sessions: Vec<SessionMemory>,
    },
    Created {
        info: SessionInfo,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    SessionsPage {
        cursor: PageCursor,
        sessions: Vec<SessionInfo>,
    },
    Info {
        info: SessionInfo,
    },
    Attached {
        info: SessionInfo,
    },
    Detached,
    /// When the session was marked seen, in Unix milliseconds.
    Seen {
        at_ms: u64,
    },
    /// The stop request was accepted; the session ends when its process does.
    Stopping {
        info: SessionInfo,
    },
    AccessGranted {
        grant: GrantInfo,
    },
    AccessRevoked {
        grant_id: String,
    },
    AccessList {
        grants: Vec<GrantInfo>,
    },
    /// Answer to `TerminalTicket`: connect to `path` and start with the `ticket`
    /// (`netd::ClientHello`); the rest is `terminal` messages.
    TerminalTicket {
        path: String,
        ticket: String,
    },
    /// Answer to the plugin requests that change or list them.
    Plugins {
        rows: Vec<PluginInfo>,
    },
    /// Answer to `PluginNotices`. `last` is the newest number given so far; it starts again with
    /// the daemon.
    PluginNotices {
        notices: Vec<PluginNotice>,
        last: u64,
    },
    /// Answer to `MeshPending`.
    MeshPending {
        rows: Vec<PendingJoinInfo>,
    },
    /// Answer to `MeshFleet`: one row per other member, in a stable order.
    MeshFleet {
        rows: Vec<FleetRowInfo>,
    },
    /// Answer to the mesh requests: the network as this machine sees it. `invitation` is set by
    /// `MeshInvite` and shown once.
    MeshNetwork {
        role: String,
        network_id: Option<String>,
        epoch: u64,
        authority: Option<String>,
        members: Vec<String>,
        invitation: Option<String>,
    },
    /// Answer to the peer access requests. `changed` counts grants written or removed.
    PeerAccess {
        grants: Vec<PeerGrantInfo>,
        epoch: u64,
        changed: u64,
        /// The machines (all of them, or the one asked about) that may tunnel to this machine's SSH.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ssh: Vec<String>,
        /// Capacity quotas offered to remote machines (absent or empty means zero quota).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        quotas: Vec<PeerQuotaInfo>,
    },
    MessageSent {
        message: AgentMessageInfo,
    },
    Messages {
        messages: Vec<AgentMessageInfo>,
    },
    MessagesPage {
        cursor: PageCursor,
        messages: Vec<AgentMessageInfo>,
    },
    MessageAcked {
        message_id: String,
    },
    WaitRegistered {
        wait: WaitInfo,
    },
    WaitUpdated {
        wait: WaitInfo,
    },
    Waits {
        waits: Vec<WaitInfo>,
    },
    AgentRegistered {
        agent: AgentInfo,
    },
    Agents {
        agents: Vec<AgentInfo>,
    },
    LabelSet {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Labels {
        labels: BTreeMap<String, String>,
    },
    Topology {
        entries: Vec<TopologyEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<TopologyCursor>,
    },
    Closed {
        target: TopologyEntry,
    },
    WorkspaceCreated {
        #[serde(with = "workspace_id")]
        workspace: WorkspaceId,
    },
    TabCreated {
        #[serde(with = "tab_id")]
        tab: TabId,
    },
    WorktreeScripts {
        repo_root: String,
        scripts: Vec<WorktreeScriptInfo>,
    },
    WorktreeScriptApproved {
        repo_root: String,
        kind: String,
        fingerprint: String,
    },
    WorktreeScriptRevoked {
        repo_root: String,
        kind: String,
    },
    WorktreeScriptResult {
        #[serde(with = "session_id")]
        session_id: SessionId,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        timed_out: bool,
        output_tail: String,
        worktree_removed: bool,
    },
    PrFeedbackStatus {
        watch: PrFeedbackWatchInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_age_ms: Option<u64>,
        poll_decision: String,
        items: Vec<PrFeedbackItemInfo>,
    },
    PrFeedbackDraftSent {
        thread_uid: String,
        dedup_key: String,
        message_uid: String,
    },
    IssuePreview {
        issue_url: String,
        repository: String,
        issue_number: u64,
        title: String,
        state: String,
        author: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
        role: String,
        worktree: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        existing_threads: Vec<IssueThreadLinkInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        existing_prs: Vec<String>,
        prepared_prompt: String,
        review_digest: String,
    },
    IssueThreadStarted {
        thread_uid: String,
        message_uid: String,
        issue_url: String,
        role: String,
        worktree: String,
    },
    IssueMutationResult {
        issue_url: String,
        action: String,
        applied: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token_required: Option<String>,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No common protocol version. The message lists what the daemon supports.
    UnsupportedVersion,
    /// A request other than `hello` arrived before the handshake.
    HandshakeRequired,
    InvalidRequest,
    FrameTooLarge,
    UnknownSession,
    PermissionDenied,
    /// The session's state does not allow the operation (for example attaching to a stopped session).
    InvalidState,
    /// An interrupted create request could not be unambiguously reconciled after a daemon restart.
    AmbiguousRecovery,
    /// A create receipt already binds this request_id to different arguments.
    IdempotencyConflict,
    /// A negotiated evidence request failed its contract or content check.
    InvalidEvidence,
    /// No session was allocated. The client may retry after capacity changes.
    ResourceCapacity,
    /// Explicit refusal by the daemon governor.
    ResourceDenied,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeScriptInfo {
    pub kind: String,
    pub program: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    pub approved: bool,
    pub approval_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFeedbackWatchInfo {
    pub thread_uid: String,
    pub pr_url: String,
    pub pr_state: String,
    pub auto_send: bool,
    pub max_auto_sends: u32,
    pub auto_sends_used: u32,
    pub poll_interval_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_polled_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_remaining: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reset_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueThreadLinkInfo {
    pub thread_uid: String,
    pub issue_url: String,
    pub role: String,
    pub worktree_path: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFeedbackItemInfo {
    pub dedup_key: String,
    pub kind: String,
    pub source_author: String,
    pub title: String,
    pub status: String,
    pub observed_at_ms: u64,
    pub draft_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_message_uid: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKindInfo {
    Brief,
    Update,
    Deliverable,
    Question,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageInfo {
    pub id: String,
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(with = "pane_id")]
    pub from: PaneId,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_pane_id")]
    pub to: Option<PaneId>,
    pub kind: MessageKindInfo,
    pub payload: String,
    pub created_at_ms: u64,
    pub acked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatusInfo {
    Pending,
    Resolved,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    #[serde(with = "session_id")]
    pub session: SessionId,
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(with = "pane_id")]
    pub pane: PaneId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitInfo {
    pub id: String,
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(with = "pane_id")]
    pub waiter: PaneId,
    pub awaited: Vec<String>,
    pub reason: String,
    pub status: WaitStatusInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRoleInfo {
    Observer,
    Writer,
}

/// A machine asking to join, and the code to compare with the one on its own screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingJoinInfo {
    pub member: String,
    pub code: String,
    pub age_secs: u64,
}

impl PendingJoinInfo {
    /// Bind a local approval or denial to both values the operator compared.
    pub fn selector(&self) -> String {
        format!("{}@{}", self.member, self.code)
    }
}

/// One machine of the network as this machine sees it. `state` is `online`, `unknown` (no signal
/// for 75 s) or `offline` (300 s). The load figures are the last valid sample and `age_secs` says how
/// old it is; a machine never heard from has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetRowInfo {
    pub id: String,
    pub state: String,
    /// `direct` or `relay`; `None` without a connection.
    pub transport: Option<String>,
    pub rtt_ms: Option<u64>,
    pub age_secs: Option<u64>,
    pub sessions: Option<u32>,
    pub mem_total_mib: Option<u64>,
    pub mem_available_mib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerGrantInfo {
    pub peer: String,
    pub workspace: String,
    pub kinds: Vec<String>,
    /// Whether the machine may read the workspace's resources. Without it `kinds` says nothing
    /// (an empty list otherwise means every kind). Older daemons did not say: they always meant yes.
    #[serde(default = "yes")]
    pub reads: bool,
    /// What it may do in the workspace's terminals, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminals: Option<crate::terminal::Access>,
}

fn yes() -> bool {
    true
}

/// Capacity quota offered to one remote machine (P15a, #159, A23). Absent means zero quota.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerQuotaInfo {
    pub peer: String,
    pub memory_mib: u64,
    pub max_sessions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    /// What the files say now. Absent when they are not valid.
    pub version: Option<String>,
    pub fingerprint: Option<String>,
    pub permissions: Vec<String>,
    /// The user file asks for it.
    pub enabled: bool,
    /// The operator approved these same files on this machine.
    pub approved: bool,
    /// The fingerprint of the running process, which may be an earlier approved version.
    pub running: Option<String>,
    pub error: Option<String>,
}

impl PluginInfo {
    /// One word for people, the same in every client.
    pub fn state(&self) -> &'static str {
        match (&self.running, &self.fingerprint) {
            (Some(r), Some(f)) if r == f => "running",
            (Some(_), _) => "running-old",
            (None, None) => "invalid",
            (None, _) if !self.enabled => "off",
            (None, _) if !self.approved => "needs-approval",
            _ => "stopped",
        }
    }
}

/// A line of plain text that a plugin asked to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotice {
    pub seq: u64,
    pub plugin: String,
    /// The session the event was about, such as `s1`.
    #[serde(with = "session_id")]
    pub session: SessionId,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantInfo {
    pub grant_id: String,
    #[serde(with = "session_id")]
    pub session: SessionId,
    pub actor: String,
    pub role: AccessRoleInfo,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTopology {
    #[serde(with = "machine_id")]
    pub machine: MachineId,
    #[serde(with = "workspace_id")]
    pub workspace: WorkspaceId,
    #[serde(with = "tab_id")]
    pub tab: TabId,
    #[serde(with = "pane_id")]
    pub pane: PaneId,
}

/// Memory of the machine as admission counts it. `None` is unknown, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineMemory {
    /// What sets the total: `machine`, or `cgroup_v2` when a limit below the machine's memory rules.
    pub limited_by: Option<String>,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub budget_bytes: Option<u64>,
    /// The daemon, its plugins and the holders, which also come out of the budget.
    pub overhead_bytes: Option<u64>,
    /// Budget left once overhead and every session are counted.
    pub budget_left_bytes: Option<u64>,
    /// Available memory less what sessions reserved and do not use yet.
    pub available_left_bytes: Option<u64>,
    /// Why something above is unknown.
    pub problem: Option<String>,
}

/// Memory of one session that has not ended. It is charged the larger of `used_bytes` and
/// `reserved_bytes`, never both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMemory {
    #[serde(with = "session_id")]
    pub id: SessionId,
    pub state: StateInfo,
    pub role: String,
    pub used_bytes: Option<u64>,
    /// `cgroup_v2` or `rss`.
    pub source: Option<String>,
    pub reserved_bytes: u64,
    /// The part of the reservation not in use yet.
    pub pending_bytes: Option<u64>,
    pub age_ms: Option<u64>,
    /// Why the use is unknown.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(with = "session_id")]
    pub id: SessionId,
    pub owner: u32,
    pub state: StateInfo,
    pub attached_clients: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<SessionTopology>,
    /// When any client last looked at this session, in Unix milliseconds (#71).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_at_ms: Option<u64>,
    /// How the holder finished reading the terminal after the exit, when the daemon saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<crate::holder::DrainInfo>,
    /// Canonical background session activity reported by the holder (`00 §3`, #642).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<crate::SessionActivity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StateInfo {
    Starting,
    Running,
    Stopping,
    Exited { status: ExitInfo },
    Terminated { status: ExitInfo },
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitInfo {
    Code(i32),
    Signal(i32),
}

impl From<ExitStatus> for ExitInfo {
    fn from(s: ExitStatus) -> Self {
        match s {
            ExitStatus::Code(c) => ExitInfo::Code(c),
            ExitStatus::Signal(n) => ExitInfo::Signal(n),
        }
    }
}

impl From<&State> for StateInfo {
    fn from(s: &State) -> Self {
        match s {
            State::Starting => StateInfo::Starting,
            State::Running => StateInfo::Running,
            State::Stopping => StateInfo::Stopping,
            State::Exited(x) => StateInfo::Exited {
                status: (*x).into(),
            },
            State::Terminated(x) => StateInfo::Terminated {
                status: (*x).into(),
            },
            State::Failed => StateInfo::Failed,
        }
    }
}

/// Optional v1 hello fields. An older reader can still decode a Response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResponse<T = Response> {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(flatten)]
    pub response: T,
}

pub const RESOLVE_PANE: &str = "resolve_pane";
