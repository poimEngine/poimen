//! Local session v1 and resource v2 server for the per-user daemon.

mod capacity;
mod capacity_tasks;
mod checks;
#[path = "mcp/mod.rs"]
mod mcp;
use crate::store::coordination::Scope;
use poimen_protocol::coordination::{COORDINATION, EVIDENCE};
mod antigravity_quota;
mod claude_quota;
mod clients;
pub use claude_quota::{
    install_statusline_bridge as install_claude_statusline_bridge,
    remove_statusline_bridge as remove_claude_statusline_bridge,
};
mod codex_quota;
mod control;
mod conversation;
mod delegation;
mod event_runs;
mod fanout;
mod issue_threads;
mod page;
mod patterns;
mod plugins;
mod pr_feedback;
mod pressure;
mod quota;
use page::Page;
use poimen_protocol::PageCursor;
mod recovery;
mod topics;
mod withdrawals;
mod worktrees;
use crate::access::{from_role_info, to_grant_info, to_holder_role};
use crate::holder_client::{
    grant_holder_access, probe_with_timeout, revoke_holder_access, spawn_holder, to_domain_exit,
};
use crate::reconcile::reconcile_sessions;
use crate::store::attempts::Process;
use crate::store::{AckResult, RegisterAgentError, RequestOutcome, Store, from_kind_info};
use crate::topology_state::{PersistedTopology, save_persisted_topology};
use crate::transport::{OwnedSocket, session_dir};
use poimen_domain::access::{ActorId, GrantId};
use poimen_domain::bus::{
    MessageId, WaitId, validate_message_scope, validate_payload, validate_request_id,
    validate_wait_scope,
};
use poimen_domain::session::{AttachError, ClientId, Event, Session, SessionId};
use poimen_domain::topology::{PaneId, TabId, Topology, WorkspaceId};
use poimen_protocol::{
    AccessRoleInfo, ErrorCode, FrameError, MessageKindInfo, PeerGrantInfo, PeerQuotaInfo, Request,
    RequestBody, Response, ResponseBody, SessionInfo, SessionTopology, StateInfo, WaitStatusInfo,
    negotiate, read_frame, write_frame,
};
use poimen_sdk::{
    AdmissionDecision, AdmissionRequest, CommunityGovernor, HostMemorySnapshot, ResourceGovernor,
    ResourceRole,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Config {
    /// Directory holding `daemon.sock` and `sessions/` (typically `$XDG_RUNTIME_DIR/poimen`).
    pub runtime_dir: PathBuf,
    /// Executable launched as a separate process to host each session PTY.
    pub holder_program: PathBuf,
    /// Fixed arguments passed to `holder_program` before `--session ...`.
    pub holder_args: Vec<String>,
    /// Numeric Unix user id that owns this daemon and its sessions.
    pub owner_uid: u32,
}

#[derive(Debug)]
pub(crate) struct SessionEntry {
    pub(crate) session: Session,
    pub(crate) reservation: AdmissionRequest,
    pub(crate) dir: PathBuf,
    pub(crate) child_pid: Option<u32>,
    pub(crate) child_birth: Option<String>,
    pub(crate) holder: Option<Process>,
    pub(crate) attempt: Option<Uuid>,
    pub(crate) topology: Option<SessionTopology>,
    /// When a client last looked at it. Kept in memory: after a restart it is unseen again.
    pub(crate) seen_at_ms: Option<u64>,
    /// How the holder finished reading the terminal after the exit, as last reported.
    pub(crate) drain: Option<poimen_protocol::holder::DrainInfo>,
    /// Canonical background session activity last reported by the holder (`00 §3`, #642).
    pub(crate) activity: Option<poimen_protocol::SessionActivity>,
}

impl SessionEntry {
    pub(crate) fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.session.id(),
            owner: self.session.owner().0,
            state: StateInfo::from(self.session.state()),
            attached_clients: self.session.attached().count() as u32,
            topology: self.topology.clone(),
            seen_at_ms: self.seen_at_ms,
            drain: self.drain,
            activity: self.activity,
        }
    }
}

struct Registry {
    next_id: u64,
    topology: Topology,
    sessions: BTreeMap<SessionId, SessionEntry>,
}

// Lock order when both are needed: registry, then store. Never keep a
// store guard across a registry lookup (including temporaries in a match).
struct Shared {
    flow_wake: std::sync::mpsc::SyncSender<()>,
    capacity_wake: std::sync::mpsc::SyncSender<()>,
    capacity_refresh: Mutex<BTreeMap<String, std::time::Instant>>,
    key: Arc<poimen_local::ListenerKey>,
    cfg: Config,
    registry: Arc<Mutex<Registry>>,
    refresh: std::sync::mpsc::SyncSender<()>,
    identity_ready: Condvar,
    result_ready: Condvar,
    delegating: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    control: control::Hub,
    quota: quota::QuotaCache,
    git: Arc<crate::git::Service>,
    patterns: std::sync::mpsc::SyncSender<()>,
    plugins: plugins::Supervisor,
    store: Mutex<Store>,
    children: Mutex<Vec<std::process::Child>>,
    next_client: AtomicU64,
    admission: Mutex<capacity::Gate>,
    roles: crate::admission::RoleCache,
    advanced: Condvar,
    withdrawals: Mutex<withdrawals::Pending>,
    stops: Mutex<BTreeSet<SessionId>>,
    creates: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    governor: Arc<dyn ResourceGovernor>,
    /// Bytes that conversations can take. Read once, when the daemon starts.
    threads_quota: u64,
    /// The agents that serve a conversation now, by its UID.
    conversations: Mutex<conversation::Live>,
    /// Worktree roots reserved against new turns during a restore.
    restoring: Mutex<BTreeSet<std::path::PathBuf>>,
    /// Checkpoints being read; cleaning skips them (P64).
    checkpoints_in_use: Mutex<std::collections::BTreeSet<String>>,
    /// The network helper, when the link is on: peer-access changes and `mesh` requests reach it.
    client_host: Mutex<Option<clients::Link>>,
    netd: std::sync::OnceLock<Arc<crate::netd_client::Netd>>,
    /// One host for every remote terminal, so peers and clients share one writer (#166).
    terminals: std::sync::OnceLock<Arc<crate::terminal_host::Host<DaemonTerminals>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bind the user-owned daemon socket and serve local protocol v1 clients until `shutdown` becomes `true`.
pub fn serve_until(cfg: Config, shutdown: Arc<AtomicBool>) -> io::Result<()> {
    serve_until_with_governor(cfg, shutdown, Box::<CommunityGovernor>::default())
}

/// Supply the governor at the binary composition root. It lives with the daemon.
pub fn serve_until_with_governor(
    cfg: Config,
    shutdown: Arc<AtomicBool>,
    governor: Box<dyn ResourceGovernor>,
) -> io::Result<()> {
    serve_inner(cfg, shutdown, governor, None)
}

/// Like [`serve_until_with_governor`], and starts the network helper when `net` is given. The
/// helper holds the network; this daemon answers, from its store and under each peer's grant, the
/// reads that peers make through it.
pub fn serve_until_with_net(
    cfg: Config,
    shutdown: Arc<AtomicBool>,
    governor: Box<dyn ResourceGovernor>,
    net: Option<crate::netd_client::NetSettings>,
) -> io::Result<()> {
    serve_inner(cfg, shutdown, governor, net)
}

fn serve_inner(
    cfg: Config,
    shutdown: Arc<AtomicBool>,
    governor: Box<dyn ResourceGovernor>,
    net: Option<crate::netd_client::NetSettings>,
) -> io::Result<()> {
    let owned = OwnedSocket::bind(&cfg.runtime_dir, cfg.owner_uid)?;
    let store = Store::open(&cfg.runtime_dir)?;
    store.lose_jobs()?;
    let (sessions, next_id, topology, report) =
        reconcile_sessions(&cfg.runtime_dir, cfg.owner_uid, &store)?;
    let adopted_set: BTreeSet<SessionId> = report.adopted.iter().copied().collect();
    let _ = store.reconcile_in_flight(&adopted_set)?;
    // An interrupted handoff may have reached the surviving PTY. Withdraw
    // uncertain grants before accepting clients. Never replay a grant as new.
    let mut pending_withdrawals = withdrawals::Pending::default();
    for session in &report.adopted {
        for id in store.interrupted_grants(*session)? {
            let finished = sessions.get(session).is_some_and(|e| {
                e.session.state().is_final() && e.holder.as_ref().is_none_or(|h| h.gone())
            });
            if finished {
                store.finish_revocation(id)?;
                continue;
            }
            match revoke_holder_access(
                &session_dir(&cfg.runtime_dir, *session),
                *session,
                &id.to_string(),
            ) {
                Ok(()) => store.finish_revocation(id)?,
                Err(_) => pending_withdrawals.schedule((*session, id), 0),
            }
        }
    }
    let registry = Arc::new(Mutex::new(Registry {
        next_id,
        topology,
        sessions,
    }));
    // Coalesce bursts of List requests. Only this registry lives across the
    // worker's IPC, so it cannot retain the store writer lock on shutdown.
    let (refresh, events) = std::sync::mpsc::sync_channel(1);
    let background = Arc::clone(&registry);
    thread::Builder::new().spawn(move || {
        while let Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            events.recv_timeout(Duration::from_secs(3))
        {
            let ids: Vec<_> = lock(&background).sessions.keys().copied().collect();
            for id in ids {
                refresh_entry(&background, id);
            }
        }
    })?;
    let governor: Arc<dyn ResourceGovernor> = governor.into();
    let plugins = plugins::Supervisor::default();
    pressure::start(
        Arc::downgrade(&registry),
        governor.clone(),
        adopted_set,
        plugins.pids.clone(),
    )?;
    let (patterns, wake) = std::sync::mpsc::sync_channel(1);
    let (flow_wake, flow_events) = std::sync::mpsc::sync_channel(1);
    let (capacity_wake, capacity_events) = std::sync::mpsc::sync_channel(1);
    let shared = Arc::new(Shared {
        flow_wake,
        capacity_wake,
        capacity_refresh: Mutex::default(),
        patterns,
        plugins,
        key: Arc::clone(&owned.key),
        threads_quota: control::threads_quota(cfg.owner_uid),
        conversations: Mutex::default(),
        restoring: Mutex::default(),
        checkpoints_in_use: Mutex::default(),
        cfg,
        identity_ready: Condvar::new(),
        result_ready: Condvar::new(),
        delegating: Mutex::default(),
        control: control::Hub::default(),
        quota: quota::QuotaCache::default(),
        git: Default::default(),
        registry,
        refresh,
        store: Mutex::new(store),
        children: Mutex::default(),
        next_client: AtomicU64::new(1),
        admission: Mutex::default(),
        roles: Default::default(),
        advanced: Condvar::new(),
        withdrawals: Mutex::new(pending_withdrawals),
        stops: Mutex::default(),
        creates: Mutex::default(),
        governor,
        client_host: Mutex::default(),
        netd: std::sync::OnceLock::new(),
        terminals: std::sync::OnceLock::new(),
    });

    event_runs::recover(&shared)?;
    event_runs::start_scheduler(Arc::downgrade(&shared), flow_events)?;
    recovery::start(Arc::downgrade(&shared))?;
    patterns::start(Arc::downgrade(&shared), wake)?;
    plugins::start(Arc::downgrade(&shared))?;
    conversation::recover(&shared)?;
    conversation::start_continuations(Arc::downgrade(&shared))?;
    // The network helper, stopped when this function returns however it returns.
    let _net = net.and_then(|mut settings| start_net(&shared, &mut settings));
    delegation::context::start(Arc::downgrade(&shared))?;
    let _clients = clients::start(&shared);
    capacity_tasks::start(Arc::downgrade(&shared), capacity_events)?;
    fanout::start(Arc::downgrade(&shared))?;
    let mut next_reap = std::time::Instant::now();
    while !shutdown.load(Ordering::SeqCst) {
        // Keep ownership of our child handles. Never wait for external holders
        // adopted after a restart, or block the listener on a still-live PTY.
        if std::time::Instant::now() >= next_reap {
            lock(&shared.children).retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            next_reap = std::time::Instant::now() + Duration::from_millis(250);
        }
        match owned.listener().accept() {
            Ok((conn, _)) => {
                if conn.set_nonblocking(false).is_err() {
                    continue;
                }
                let s = shared.clone();
                let client_id = ClientId(s.next_client.fetch_add(1, Ordering::SeqCst));
                let _ = thread::Builder::new().spawn(move || handle_client(s, conn, client_id));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                poimen_local::wait_client(owned.listener(), Duration::from_millis(15));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Run the daemon until the process exits.
pub fn serve(cfg: Config) -> io::Result<()> {
    serve_until(cfg, Arc::new(AtomicBool::new(false)))
}

fn send(conn: &mut UnixStream, id: u64, body: ResponseBody) -> Result<(), FrameError> {
    if matches!(body, ResponseBody::HelloOk { .. }) {
        return write_frame(
            conn,
            &poimen_protocol::HelloResponse {
                capabilities: vec![
                    poimen_protocol::RESOLVE_PANE.into(),
                    COORDINATION.into(),
                    EVIDENCE.into(),
                    poimen_protocol::CLOSE_EMPTY.into(),
                ],
                response: Response { id, body },
            },
        );
    }
    match write_frame(conn, &Response { id, body }) {
        Err(FrameError::TooLarge(_)) => write_frame(
            conn,
            &Response {
                id,
                body: err(ErrorCode::FrameTooLarge, "response exceeds frame budget"),
            },
        ),
        other => other,
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> ResponseBody {
    ResponseBody::Error {
        code,
        message: message.into(),
    }
}

fn policy_probe(
    governor: &dyn ResourceGovernor,
    estimate_mib: u32,
    budget_mib: u32,
) -> ResponseBody {
    use poimen_protocol::PolicyDecision;
    if estimate_mib == 0 || budget_mib == 0 {
        return err(
            ErrorCode::InvalidRequest,
            "estimate and budget must be positive",
        );
    }
    let bytes = u64::from(budget_mib) << 20;
    let host = HostMemorySnapshot {
        total_bytes: bytes,
        available_bytes: bytes,
        budget_bytes: bytes,
    };
    let request = AdmissionRequest {
        role: ResourceRole::Worker,
        estimated_bytes: u64::from(estimate_mib) << 20,
    };
    let (decision, reason) = match governor.admit(&request, &host, &[]) {
        AdmissionDecision::Allow => (PolicyDecision::Allow, None),
        AdmissionDecision::Queue { reason } => (PolicyDecision::Queue, Some(reason)),
        AdmissionDecision::Deny { reason } => (PolicyDecision::Deny, Some(reason)),
    };
    ResponseBody::PolicyProbe {
        active: governor.name().into(),
        decision,
        reason,
    }
}

fn handle_client(shared: Arc<Shared>, mut conn: UnixStream, client_id: ClientId) {
    let Ok(lineage) = poimen_local::peer_lineage(&conn, shared.cfg.owner_uid) else {
        return;
    };
    let mut greeted = false;
    loop {
        let envelope: poimen_local::Envelope<Request> = match read_frame(&mut conn) {
            Ok(r) => r,
            Err(FrameError::Json(e)) => {
                let _ = send(&mut conn, 0, err(ErrorCode::InvalidRequest, e.to_string()));
                continue;
            }
            Err(FrameError::TooLarge(_)) => {
                let _ = send(
                    &mut conn,
                    0,
                    err(ErrorCode::FrameTooLarge, "frame over the limit; closing"),
                );
                break;
            }
            Err(_) => break,
        };
        let authenticated = shared.key.accepts(&envelope);
        let req = envelope.request;
        let id = req.id;
        // Resolve once per authenticated request. Scope also travels to the
        // pagers so a continuation cannot expand the caller's view.
        let scope = if greeted
            && !matches!(
                req.body,
                RequestBody::Hello { .. } | RequestBody::Coordinate { .. }
            ) {
            match authorize_peer(&shared, &lineage, &req.body) {
                Ok(scope) => scope,
                Err(()) => {
                    if send(
                        &mut conn,
                        id,
                        err(
                            ErrorCode::PermissionDenied,
                            "request outside the calling pane",
                        ),
                    )
                    .is_err()
                    {
                        break;
                    }
                    continue;
                }
            }
        } else {
            None
        };
        let body = match req.body {
            RequestBody::Hello { versions } if versions.contains(&2) && authenticated => {
                control::serve(&shared, &mut conn, &lineage, id);
                break;
            }
            RequestBody::Hello { versions } if versions.contains(&2) => {
                greeted = false;
                err(
                    ErrorCode::PermissionDenied,
                    "missing or invalid daemon credential",
                )
            }
            RequestBody::Hello { versions } => match negotiate(&versions) {
                Some(_) if !authenticated => {
                    greeted = false;
                    err(
                        ErrorCode::PermissionDenied,
                        "missing or invalid daemon credential",
                    )
                }
                Some(version) => {
                    greeted = true;
                    ResponseBody::HelloOk { version }
                }
                None => {
                    greeted = false;
                    err(
                        ErrorCode::UnsupportedVersion,
                        "this daemon speaks versions 1 and 2",
                    )
                }
            },
            _ if !greeted => err(ErrorCode::HandshakeRequired, "send hello first"),
            RequestBody::Coordinate { action } => mcp::handle(&shared, &conn, &lineage, action),
            RequestBody::Backlog { workspace, action } => {
                if !lock(&shared.registry)
                    .topology
                    .workspaces()
                    .contains_key(&workspace)
                {
                    err(ErrorCode::InvalidRequest, "unknown workspace")
                } else {
                    let ws = workspace.to_string();
                    let result = match *action {
                        poimen_protocol::coordination::TaskAction::Import { issue_url } => {
                            crate::git::fetch_issue_via_gh(&issue_url)
                                .map_err(io::Error::other)
                                .and_then(|(issue, linked_prs)| {
                                    lock(&shared.store).import_github_issue(
                                        &ws,
                                        &issue.title,
                                        &issue.body,
                                        &issue.url,
                                        linked_prs,
                                    )
                                })
                        }
                        other => lock(&shared.store).backlog(&ws, other),
                    };
                    match result {
                        Ok(data) => ResponseBody::Backlog { data },
                        Err(e) => err(ErrorCode::InvalidRequest, e.to_string()),
                    }
                }
            }
            RequestBody::EventRun { action } => event_runs::handle(&shared, &conn, action),
            RequestBody::Topic { action } => topics::handle_operator(&shared, scope, action),
            RequestBody::CreateAgent {
                policy,
                program,
                args,
                cwd,
                workspace,
                tab,
                extra_env,
            } => {
                let agent = Scope {
                    policy: *policy,
                    root: Uuid::now_v7().to_string(),
                    depth: 0,
                    cwd: cwd.clone().unwrap_or_default(),
                };
                handle_create(
                    &shared,
                    &conn,
                    &program,
                    &args,
                    cwd.as_deref(),
                    scope.or(workspace),
                    tab,
                    None,
                    &extra_env,
                    Some(&agent),
                    scope.is_none(),
                    None,
                )
            }
            RequestBody::Create {
                program,
                args,
                cwd,
                workspace,
                tab,
                request_id,
                extra_env,
            } => handle_create(
                &shared,
                &conn,
                &program,
                &args,
                cwd.as_deref(),
                scope.or(workspace),
                tab,
                request_id.as_deref(),
                &extra_env,
                None,
                scope.is_none(),
                None,
            ),
            RequestBody::List => handle_list(&shared, None, scope),
            RequestBody::ListAfter { cursor } => handle_list(&shared, Some(cursor), scope),
            RequestBody::PolicyProbe {
                estimate_mib,
                budget_mib,
            } => policy_probe(shared.governor.as_ref(), estimate_mib, budget_mib),
            RequestBody::Resources => shared.resources(),
            RequestBody::CapacityTask { workspace, action } => {
                capacity_tasks::handle(&shared, workspace, *action)
            }
            RequestBody::ResolvePane { pane } => handle_resolve_pane(&shared, pane),
            RequestBody::Inspect { session } => handle_inspect(&shared, session),
            RequestBody::Attach { session } => handle_attach(&shared, session, client_id),
            RequestBody::Detach { session } => handle_detach(&shared, session, client_id),
            RequestBody::MarkSeen { session } => handle_seen(&shared, session),
            RequestBody::Stop { session } => handle_stop(&shared, session),
            RequestBody::PeerGrant {
                peer,
                workspace,
                kinds,
            } => handle_peer_grant(&shared, &peer, &workspace, &kinds),
            RequestBody::PeerTerminals {
                peer,
                workspace,
                access,
            } => handle_peer_terminals(&shared, &peer, &workspace, access),
            RequestBody::PeerSsh { peer, allow } => handle_peer_ssh(&shared, &peer, allow),
            RequestBody::PeerQuota {
                peer,
                memory_mib,
                max_sessions,
            } => handle_peer_quota(&shared, &peer, memory_mib, max_sessions),
            RequestBody::TerminalTicket { peer } => handle_terminal_ticket(&shared, &peer),
            RequestBody::PeerRevoke { peer, workspace } => {
                handle_peer_revoke(&shared, &peer, workspace.as_deref())
            }
            RequestBody::PeerGrants { peer } => handle_peer_grants(&shared, peer.as_deref(), 0),
            request @ (RequestBody::PluginList
            | RequestBody::PluginEnable { .. }
            | RequestBody::PluginDisable { .. }
            | RequestBody::PluginReload { .. }
            | RequestBody::PluginNotices { .. }) => plugins::handle(&shared, request),
            request @ (RequestBody::WorktreeScriptsList { .. }
            | RequestBody::WorktreeScriptApprove { .. }
            | RequestBody::WorktreeScriptRevoke { .. }
            | RequestBody::WorktreeScriptRun { .. }) => worktrees::handle(&shared, &conn, request),
            request @ (RequestBody::PrFeedbackWatch { .. }
            | RequestBody::PrFeedbackStatus { .. }
            | RequestBody::PrFeedbackSetAutoSend { .. }
            | RequestBody::PrFeedbackPoll { .. }
            | RequestBody::PrFeedbackSendDraft { .. }) => pr_feedback::handle(&shared, request),
            request @ (RequestBody::IssuePreview { .. }
            | RequestBody::IssueStartThread { .. }
            | RequestBody::IssueMutate { .. }) => issue_threads::handle(&shared, request),
            request @ (RequestBody::MeshCreate { .. }
            | RequestBody::MeshInvite { .. }
            | RequestBody::MeshJoin { .. }
            | RequestBody::MeshRemove { .. }
            | RequestBody::MeshStatus
            | RequestBody::MeshFleet
            | RequestBody::MeshPair
            | RequestBody::MeshPending
            | RequestBody::MeshApprove { .. }
            | RequestBody::MeshDeny { .. }) => forward_to_net(&shared, request),
            RequestBody::GrantAccess {
                session,
                actor,
                role,
            } => handle_grant_access(&shared, session, &actor, role),
            RequestBody::RevokeAccess { session, grant_id } => {
                handle_revoke_access(&shared, session, &grant_id)
            }
            RequestBody::ListAccess { session } => handle_list_access(&shared, session),
            RequestBody::SendMessage {
                workspace,
                from,
                to,
                kind,
                payload,
            } => handle_send_message(&shared, workspace, from, to, kind, &payload),
            RequestBody::ReadMessages {
                workspace,
                pane,
                unread_only,
                limit,
            } => handle_read_messages(&shared, workspace, pane, unread_only, limit, None),
            RequestBody::ReadMessagesAfter {
                workspace,
                pane,
                unread_only,
                limit,
                cursor,
            } => handle_read_messages(&shared, workspace, pane, unread_only, limit, Some(cursor)),
            RequestBody::AckMessage { message_id, pane } => {
                handle_ack_message(&shared, &message_id, pane)
            }
            RequestBody::RegisterWait {
                workspace,
                waiter,
                awaited,
                reason,
            } => handle_register_wait(&shared, workspace, waiter, &awaited, &reason),
            RequestBody::ResolveWait { wait_id, summary } => {
                handle_update_wait(&shared, &wait_id, WaitStatusInfo::Resolved, &summary)
            }
            RequestBody::CancelWait { wait_id, reason } => {
                handle_update_wait(&shared, &wait_id, WaitStatusInfo::Canceled, &reason)
            }
            RequestBody::ListWaits { workspace, waiter } => {
                handle_list_waits(&shared, workspace, waiter)
            }
            RequestBody::RegisterAgent {
                name,
                session,
                workspace,
                pane,
                provider,
                role,
                model,
                worktree_path,
            } => handle_register_agent(
                &shared,
                &name,
                session,
                workspace,
                pane,
                provider.as_deref(),
                role.as_deref(),
                model.as_deref(),
                worktree_path.as_deref(),
            ),
            RequestBody::ListAgents { workspace } => {
                handle_list_agents(&shared, scope.or(workspace))
            }
            RequestBody::ListTopology { cursor } => {
                page::topology(&lock(&shared.registry).topology, cursor, scope)
            }
            RequestBody::CreateWorkspace => handle_create_workspace(&shared),
            RequestBody::CloseEmpty { target, tabs } => handle_close_empty(
                &mut lock(&shared.registry),
                &shared.store,
                &shared.cfg.runtime_dir,
                target,
                tabs,
            ),
            RequestBody::SetLabel { target, label } => {
                handle_set_label(&shared, &target, label.as_deref())
            }
            RequestBody::ListLabels => match lock(&shared.store).list_labels() {
                Ok(mut labels) => {
                    if let Some(ws) = scope {
                        let prefix = ws.to_string();
                        labels.retain(|name, _| name.split(':').next() == Some(&prefix));
                    }
                    ResponseBody::Labels { labels }
                }
                Err(e) => err(ErrorCode::Internal, e.to_string()),
            },
            RequestBody::CreateTab { workspace } => handle_create_tab(&shared, workspace),
        };
        if send(&mut conn, id, body).is_err() {
            break;
        }
    }

    // Detach this client from every session it attached to; never alters lifecycle state.
    let mut reg = lock(&shared.registry);
    for entry in reg.sessions.values_mut() {
        entry.session.detach(client_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_create<'a>(
    shared: &Shared,
    requester: impl Into<capacity::Caller<'a>>,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
    request_id: Option<&str>,
    extra_env: &BTreeMap<String, String>,
    scope: Option<&Scope>,
    trusted_role: bool,
    requested_bytes: Option<u64>,
) -> ResponseBody {
    if let Some(scope) = scope
        && (poimen_config::validate_slug(&scope.policy.name).is_err()
            || poimen_config::PermissionCeiling::parse_str(&scope.policy.permission_ceiling)
                .is_none())
    {
        return err(ErrorCode::InvalidRequest, "invalid agent policy");
    }
    if !poimen_domain::session::valid_environment(extra_env) {
        return err(ErrorCode::InvalidRequest, "invalid session environment");
    }
    if program.trim().is_empty() {
        return err(ErrorCode::InvalidRequest, "program must not be empty");
    }
    if let Some(rid) = request_id
        && let Err(e) = validate_request_id(rid)
    {
        return err(ErrorCode::InvalidRequest, e.to_string());
    }

    // Only identical request IDs wait for one another across process launch.
    // Drop the map lock before taking the per-request guard or any other lock.
    let serial = request_id.map(|rid| {
        let mut locks = lock(&shared.creates);
        locks.retain(|_, entry| entry.strong_count() > 0);
        let entry = locks.entry(rid.to_owned()).or_default();
        let serial = entry.upgrade().unwrap_or_default();
        *entry = Arc::downgrade(&serial);
        serial
    });
    let _guard = serial.as_deref().map(lock);
    let digest = {
        use sha2::{Digest, Sha256};
        // A tuple preserves argument boundaries. BTreeMap canonicalizes the environment.
        let bytes = serde_json::to_vec(&(
            "poimen-create-v1",
            program,
            args,
            cwd,
            workspace.map(|id| id.to_string()),
            tab.map(|id| id.to_string()),
            extra_env,
        ))
        .expect("strings and ordered string maps are JSON serializable");
        format!("{:x}", Sha256::digest(bytes))
    };
    if let Some(rid) = request_id {
        match lock(&shared.store).conflicting_create(rid, &digest) {
            Ok(true) => {
                return err(
                    ErrorCode::IdempotencyConflict,
                    "request_id already used with different create arguments",
                );
            }
            Err(e) => {
                return err(
                    ErrorCode::Internal,
                    format!("failed to verify create receipt: {e}"),
                );
            }
            Ok(false) => {}
        }
        let outcome = lock(&shared.store).lookup_request(rid);
        match outcome {
            Ok(Some(RequestOutcome::Completed { session })) => {
                if let Some(entry) = lock(&shared.registry).sessions.get(&session)
                    && entry.child_pid.is_some()
                {
                    if workspace
                        .is_some_and(|ws| entry.topology.as_ref().is_none_or(|t| t.workspace != ws))
                    {
                        return err(
                            ErrorCode::PermissionDenied,
                            "create receipt outside the requested workspace",
                        );
                    }
                    return ResponseBody::Created { info: entry.info() };
                }
                return err(
                    ErrorCode::AmbiguousRecovery,
                    format!(
                        "request {rid} completed as {session}, but that session is no longer running"
                    ),
                );
            }
            Ok(Some(RequestOutcome::InFlight { session })) => {
                return err(
                    ErrorCode::AmbiguousRecovery,
                    format!("request {rid} is already in flight for {session}"),
                );
            }
            Ok(Some(RequestOutcome::Ambiguous { session, message })) => {
                return err(
                    ErrorCode::AmbiguousRecovery,
                    format!("request {rid} ({session}): {message}"),
                );
            }
            Ok(Some(RequestOutcome::Failed { message })) => {
                return err(ErrorCode::Internal, message);
            }
            Ok(None) => {}
            Err(e) => {
                return err(
                    ErrorCode::Internal,
                    format!("failed to read durable request store: {e}"),
                );
            }
        }
    }

    let mut reservation = shared.roles.request(
        extra_env.get("POIMEN_ROLE").map(String::as_str),
        trusted_role,
    );
    if let Some(bytes) = requested_bytes {
        reservation.role = ResourceRole::Worker;
        reservation.estimated_bytes = bytes;
    }
    let launch = match capacity::reserve(
        shared,
        requester.into(),
        request_id,
        &digest,
        reservation,
        workspace,
        tab,
    ) {
        Ok(launch) => launch,
        Err((code, message)) => return err(code, message),
    };
    start_reserved(
        shared, launch, program, args, cwd, extra_env, scope, false, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_reserved(
    shared: &Shared,
    launch: capacity::Launch,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    extra_env: &BTreeMap<String, String>,
    scope: Option<&Scope>,
    managed: bool,
    // On pipes, without a terminal.
    frames: bool,
) -> ResponseBody {
    let frame_budget = if frames {
        let budget = lock(&shared.store).flow_chat_buffer(launch.id);
        match budget {
            Ok(bytes) => bytes,
            Err(_) => {
                launch.abandon(shared, "flow chat budget unavailable");
                return err(ErrorCode::Internal, "flow chat budget unavailable");
            }
        }
    } else {
        None
    };
    let capacity::Launch { uid, id, dir, ctx } = launch;
    if let Some(scope) = scope {
        let registration = lock(&shared.store).bind_agent(id, ctx.pane, uid, scope);
        if let Err(failure) = registration {
            let mut registry = lock(&shared.registry);
            if let Some(entry) = registry.sessions.get_mut(&id) {
                let _ = entry.session.apply(Event::StartFailed);
            }
            registry.topology.close_pane(ctx.pane);
            shared.identity_ready.notify_all();
            let _ = lock(&shared.store).release(uid, Some("agent registration failed"));
            return match failure {
                RegisterAgentError::DuplicateName => {
                    err(ErrorCode::InvalidRequest, "duplicate agent name")
                }
                RegisterAgentError::Io(_) => err(ErrorCode::Internal, "agent registration failed"),
            };
        }
    }
    let mut bound = None;
    let result = spawn_holder(
        |process| {
            let store = lock(&shared.store);
            if managed && !store.pattern_live(uid).unwrap_or(false) {
                return Err(io::Error::other("pattern no longer active"));
            }
            store.bind_process(uid, process)?;
            bound = Some(process.clone());
            Ok(())
        },
        &shared.children,
        &shared.cfg.holder_program,
        &shared.cfg.holder_args,
        id,
        &dir,
        &ctx,
        program,
        args,
        cwd,
        extra_env,
        frames,
        frame_budget,
    );
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::Internal, "session vanished during create");
    };
    if let Some(process) = bound {
        entry.holder = Some(process.clone());
        // Also wake operator requests on an ambiguous ordinary start.
        shared.identity_ready.notify_all();
        if let Ok(meta) = result
            && meta
                .topology
                .as_ref()
                .is_none_or(|t| Some(t) == entry.topology.as_ref())
            && lock(&shared.store)
                .confirm(uid, &process, meta.child_pid)
                .is_ok()
        {
            let _ = entry.session.apply(Event::Started);
            entry.child_pid = Some(meta.child_pid);
            entry.child_birth = poimen_local::process_birth(meta.child_pid).ok();
            return ResponseBody::Created { info: entry.info() };
        }
        // The frame may have arrived. Leave Starting charged until the
        // controller proves death or confirms this very same process.
        return err(
            ErrorCode::AmbiguousRecovery,
            format!("unconfirmed start for {id}; check the session before retrying"),
        );
    }
    let msg = format!("failed to start holder: {}", result.unwrap_err());
    let _ = entry.session.apply(Event::StartFailed);
    if scope.is_some() {
        let _ = lock(&shared.store).unbind_failed_agent(id);
    }
    let released = lock(&shared.store).release(uid, Some(&msg));
    reg.topology.close_pane(ctx.pane);
    shared.identity_ready.notify_all();
    err(
        ErrorCode::Internal,
        released.err().map(|e| e.to_string()).unwrap_or(msg),
    )
}

fn refresh_entry(registry: &Mutex<Registry>, id: SessionId) {
    refresh_entry_with_timeout(registry, id, Duration::from_secs(5));
}

fn refresh_entry_with_timeout(registry: &Mutex<Registry>, id: SessionId, timeout: Duration) {
    let (dir, holder, child_pid, attempt) = {
        let reg = lock(registry);
        let Some(entry) = reg.sessions.get(&id) else {
            return;
        };
        if entry.session.state().is_final() {
            return;
        }
        let (Some(holder), Some(child)) = (entry.holder.clone(), entry.child_pid) else {
            return;
        };
        (entry.dir.clone(), holder, child, entry.attempt)
    };
    let mut observed_activity = None;
    let event = if holder.gone() {
        crate::cleanup::may_retire(&dir, id, holder.pid, Some(child_pid))
            .then_some((Event::HolderLost, None))
    } else {
        match probe_with_timeout(&dir, id, timeout) {
            Ok((meta, st))
                if st.child_pid == child_pid && holder.verify(meta.holder_pid).is_ok() =>
            {
                observed_activity = st.activity;
                st.exit
                    .filter(|_| !crate::cleanup::pending(&dir, id, holder.pid, child_pid))
                    .map(|e| (Event::ProcessExited(to_domain_exit(e)), st.drain))
            }
            _ => None,
        }
    };
    if event.is_some() || observed_activity.is_some() {
        let mut reg = lock(registry);
        if let Some(entry) = reg.sessions.get_mut(&id)
            && entry.attempt == attempt
            && entry.holder.as_ref() == Some(&holder)
            && entry.child_pid == Some(child_pid)
            && !entry.session.state().is_final()
        {
            if let Some(act) = observed_activity {
                entry.activity = Some(act);
            }
            if let Some((event, drain)) = event {
                let _ = entry.session.apply(event);
                entry.drain = drain;
            }
        }
    }
}

fn handle_create_workspace(shared: &Shared) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let before = reg.topology.counters();
    let workspace = reg.topology.allocate_workspace();
    let persisted = PersistedTopology::from_state(&reg.topology, reg.next_id);
    if let Err(e) = save_persisted_topology(&shared.cfg.runtime_dir, &persisted) {
        reg.topology.discard_unpublished(before);
        return err(
            ErrorCode::Internal,
            format!("failed to persist topology: {e}"),
        );
    }
    ResponseBody::WorkspaceCreated { workspace }
}

fn handle_create_tab(shared: &Shared, workspace: WorkspaceId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let before = reg.topology.counters();
    let tab = match reg.topology.allocate_tab(workspace) {
        Ok(t) => t,
        Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
    };
    let persisted = PersistedTopology::from_state(&reg.topology, reg.next_id);
    if let Err(e) = save_persisted_topology(&shared.cfg.runtime_dir, &persisted) {
        reg.topology.discard_unpublished(before);
        return err(
            ErrorCode::Internal,
            format!("failed to persist topology: {e}"),
        );
    }
    ResponseBody::TabCreated { tab }
}

fn handle_close_empty(
    reg: &mut Registry,
    store: &Mutex<Store>,
    runtime: &std::path::Path,
    target: poimen_protocol::TopologyEntry,
    tabs: Vec<String>,
) -> ResponseBody {
    let Some(current) = reg.topology.workspaces().get(&target.workspace) else {
        return err(ErrorCode::InvalidRequest, "unknown workspace");
    };
    let expected = current
        .iter()
        .filter(|id| target.tab.is_none_or(|t| t == **id));
    if expected.map(ToString::to_string).ne(tabs) {
        return err(
            ErrorCode::InvalidState,
            "tabs changed, review before closing",
        );
    }

    // Stopped sessions keep their metadata for history, but no longer own a live pane.
    let mut next = reg.topology.clone();
    for entry in reg.sessions.values() {
        if let Some(loc) = &entry.topology
            && loc.workspace == target.workspace
            && target.tab.is_none_or(|t| t == loc.tab)
            && entry.session.state().is_final()
        {
            next.close_pane(loc.pane);
        }
    }
    if !next.close_empty(target.workspace, target.tab) {
        return err(
            ErrorCode::InvalidState,
            "target missing or still has live panes",
        );
    }
    let persisted = PersistedTopology::from_state(&next, reg.next_id);
    if let Err(e) = save_persisted_topology(runtime, &persisted) {
        return err(
            ErrorCode::Internal,
            format!("failed to persist topology: {e}"),
        );
    }
    reg.topology = next;
    if let Err(e) = lock(store).clear_closed_labels(target) {
        return err(
            ErrorCode::Internal,
            format!("closed, could not clear names: {e}"),
        );
    }
    ResponseBody::Closed { target }
}

const MAX_LABEL_CHARS: usize = 32;

/// Names a workspace (`w1`), tab (`w1:t1`) or pane (`w1:p1`). Ids never change; the name is display-only.
fn handle_set_label(shared: &Shared, target: &str, label: Option<&str>) -> ResponseBody {
    let label = label.map(str::trim).filter(|l| !l.is_empty());
    if let Some(l) = label
        && (l.chars().count() > MAX_LABEL_CHARS || l.chars().any(char::is_control))
    {
        return err(
            ErrorCode::InvalidRequest,
            format!("name must be 1-{MAX_LABEL_CHARS} characters without control characters"),
        );
    }
    let registry = lock(&shared.registry);
    let targets = registry.topology.workspaces();
    // Siblings share a scope: a name is unique among workspaces, or within one workspace's tabs or panes.
    let scope = if let Ok(w) = target.parse::<WorkspaceId>() {
        targets.contains_key(&w).then(|| "ws".to_string())
    } else if let Ok(t) = target.parse::<TabId>() {
        targets
            .get(&t.workspace())
            .is_some_and(|tabs| tabs.contains(&t))
            .then(|| format!("{}:t", t.workspace()))
    } else if let Ok(p) = target.parse::<PaneId>() {
        registry
            .topology
            .session_for_pane(p)
            .is_some()
            .then(|| format!("{}:p", p.workspace()))
    } else {
        None
    };
    let Some(scope) = scope else {
        return err(
            ErrorCode::InvalidRequest,
            format!("unknown workspace, tab or pane {target:?}"),
        );
    };
    match lock(&shared.store).set_label(target, &scope, label) {
        Ok(true) => ResponseBody::LabelSet {
            target: target.to_string(),
            label: label.map(str::to_string),
        },
        Ok(false) => err(
            ErrorCode::InvalidRequest,
            "another item at the same level already uses that name".to_string(),
        ),
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_list(
    shared: &Shared,
    cursor: Option<PageCursor>,
    scope: Option<WorkspaceId>,
) -> ResponseBody {
    let body = session_page(&lock(&shared.registry).sessions, cursor, scope);
    if cursor.is_none() {
        let _ = shared.refresh.try_send(());
    }
    body
}

fn session_page(
    sessions: &BTreeMap<SessionId, SessionEntry>,
    cursor: Option<PageCursor>,
    scope: Option<WorkspaceId>,
) -> ResponseBody {
    use std::ops::Bound::{Excluded, Included};
    let bounds = match cursor {
        Some(c) if c.after == 0 || c.after >= c.through => {
            return err(ErrorCode::InvalidRequest, "invalid session cursor");
        }
        Some(c) => c,
        None => PageCursor {
            after: 0,
            through: sessions.last_key_value().map_or(0, |(id, _)| id.number()),
        },
    };
    let mut page = Page::new();
    for (id, entry) in sessions.range((
        Excluded(SessionId::new(bounds.after)),
        Included(SessionId::new(bounds.through)),
    )) {
        if scope.is_some_and(|ws| entry.topology.as_ref().is_none_or(|t| t.workspace != ws)) {
            continue;
        }
        if !page.push(id.number(), entry.info()) {
            break;
        }
    }
    page.finish(bounds.through, |sessions, cursor| match cursor {
        Some(cursor) => ResponseBody::SessionsPage { sessions, cursor },
        None => ResponseBody::Sessions { sessions },
    })
}

fn handle_resolve_pane(shared: &Shared, pane: PaneId) -> ResponseBody {
    let missing = || {
        err(
            ErrorCode::UnknownSession,
            format!("no live session owns pane {pane}"),
        )
    };
    let Some(id) = lock(&shared.registry).topology.session_for_pane(pane) else {
        return missing();
    };
    // Only the requested holder is queried. Revalidate the association
    // after that IPC, without retaining the registry lock across the call.
    refresh_entry(&shared.registry, id);
    let reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get(&id) else {
        return missing();
    };
    if reg.topology.session_for_pane(pane) != Some(id)
        || entry.topology.as_ref().is_none_or(|t| t.pane != pane)
        || !matches!(
            entry.session.state(),
            poimen_domain::session::State::Running
        )
    {
        return missing();
    }
    ResponseBody::Info { info: entry.info() }
}

fn handle_inspect(shared: &Shared, id: SessionId) -> ResponseBody {
    refresh_entry(&shared.registry, id);
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    ResponseBody::Info { info: entry.info() }
}

fn handle_attach(shared: &Shared, id: SessionId, client_id: ClientId) -> ResponseBody {
    refresh_entry(&shared.registry, id);
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    match entry.session.attach(client_id) {
        Ok(()) => ResponseBody::Attached { info: entry.info() },
        Err(AttachError::NotRunning(state)) => err(
            ErrorCode::InvalidState,
            format!("session {id} is not running ({state:?})"),
        ),
        Err(AttachError::AlreadyAttached(_)) => err(
            ErrorCode::InvalidState,
            format!("client is already attached to {id}"),
        ),
    }
}

fn handle_detach(shared: &Shared, id: SessionId, client_id: ClientId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    entry.session.detach(client_id);
    ResponseBody::Detached
}

fn handle_seen(shared: &Shared, id: SessionId) -> ResponseBody {
    let mut reg = lock(&shared.registry);
    let Some(entry) = reg.sessions.get_mut(&id) else {
        return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    // The clock can go back; a later look must still count as later.
    let at_ms = now.max(entry.seen_at_ms.map_or(0, |s| s + 1));
    entry.seen_at_ms = Some(at_ms);
    ResponseBody::Seen { at_ms }
}

fn handle_stop(shared: &Shared, id: SessionId) -> ResponseBody {
    refresh_entry(&shared.registry, id);
    let (dir, info, holder, child) = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get_mut(&id) else {
            return err(ErrorCode::UnknownSession, format!("unknown session {id}"));
        };
        if let Err(e) = entry.session.apply(Event::TerminateRequested) {
            return err(
                ErrorCode::InvalidState,
                format!("cannot stop session {id} from state {:?}", e.from),
            );
        }
        let (Some(holder), Some(child)) = (entry.holder.clone(), entry.child_pid) else {
            return err(ErrorCode::InvalidState, "unconfirmed holder");
        };
        (entry.dir.clone(), entry.info(), holder, child)
    };

    if !lock(&shared.stops).insert(id) {
        return err(
            ErrorCode::InvalidState,
            format!("stop already pending for {id}"),
        );
    }
    let outcome = crate::cleanup::terminate(&dir, id, &holder, child, shared.governor.as_ref());
    lock(&shared.stops).remove(&id);
    match outcome {
        Ok(exit) => {
            if let Some(entry) = lock(&shared.registry).sessions.get_mut(&id) {
                let _ = entry.session.apply(Event::ProcessExited(exit));
            }
            ResponseBody::Stopping { info }
        }
        Err(e) => err(
            ErrorCode::Internal,
            format!("stop unconfirmed for {id}: {e}"),
        ),
    }
}

fn handle_grant_access(
    shared: &Shared,
    session: SessionId,
    actor: &str,
    role: AccessRoleInfo,
) -> ResponseBody {
    let actor_id = match ActorId::parse(actor) {
        Ok(a) => a,
        Err(msg) => return err(ErrorCode::InvalidRequest, msg),
    };
    let domain_role = from_role_info(role);
    let dir = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get_mut(&session) else {
            return err(
                ErrorCode::UnknownSession,
                format!("unknown session {session}"),
            );
        };
        if entry.child_pid.is_none() || entry.session.state().is_final() {
            return err(ErrorCode::InvalidState, "holder unavailable");
        }
        entry.dir.clone()
    };
    let grant = match lock(&shared.store).reserve_grant(session, actor_id, domain_role) {
        Ok(grant) => grant,
        Err(e) => return err(ErrorCode::Internal, format!("cannot reserve grant: {e}")),
    };
    let result = grant_holder_access(
        &dir,
        session,
        &grant.id.to_string(),
        to_holder_role(domain_role),
    )
    .and_then(|_| lock(&shared.store).activate_grant(grant.id));
    if let Err(e) = result {
        // Only a failed delivery is eligible for compensation. An ordinary
        // in-flight grant is also pending, so never sweep all pending rows.
        let reason = match withdrawals::withdraw(shared, &dir, session, grant.id) {
            Ok(()) => format!("cannot activate grant: {e}"),
            Err(_) => format!(
                "cannot activate grant {}: {e} (revocation pending)",
                grant.id
            ),
        };
        return err(ErrorCode::Internal, reason);
    }
    ResponseBody::AccessGranted {
        grant: to_grant_info(&grant),
    }
}

fn handle_revoke_access(shared: &Shared, session: SessionId, grant_id: &str) -> ResponseBody {
    let parsed: GrantId = match grant_id.parse() {
        Ok(g) => g,
        Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
    };
    let (dir, holder_gone) = {
        let reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get(&session) else {
            return err(
                ErrorCode::UnknownSession,
                format!("unknown session {session}"),
            );
        };
        let gone =
            entry.session.state().is_final() && entry.holder.as_ref().is_none_or(|h| h.gone());
        (entry.dir.clone(), gone)
    };
    match lock(&shared.store).begin_revocation(session, parsed) {
        Ok(false) => {
            return err(
                ErrorCode::InvalidRequest,
                format!("unknown or already revoked grant {grant_id} on {session}"),
            );
        }
        Err(e) => {
            return err(
                ErrorCode::Internal,
                format!("cannot record revocation: {e}"),
            );
        }
        Ok(true) => {}
    }
    if holder_gone {
        if let Err(e) = lock(&shared.store).finish_revocation(parsed) {
            return err(
                ErrorCode::Internal,
                format!("cannot finish revocation: {e}"),
            );
        }
        return ResponseBody::AccessRevoked {
            grant_id: grant_id.to_owned(),
        };
    }
    if let Err(e) = withdrawals::withdraw(shared, &dir, session, parsed) {
        return err(ErrorCode::Internal, format!("revocation pending: {e}"));
    }
    ResponseBody::AccessRevoked {
        grant_id: grant_id.to_owned(),
    }
}

/// An operator's `mesh` request goes to the network helper, which holds the network; its answer
/// comes back as it is. Without a helper there is nothing to ask.
fn forward_to_net(shared: &Shared, request: RequestBody) -> ResponseBody {
    let Some(netd) = shared.netd.get() else {
        return err(
            ErrorCode::InvalidState,
            "the network link is off: run `poimen mesh enable` (and keep poimen-net next to poimen), then restart the daemon",
        );
    };
    // A join waits for another machine, up to what the operator allowed.
    let wait = match &request {
        RequestBody::MeshJoin { wait_ms, .. } => Duration::from_millis(u64::from(*wait_ms)),
        _ => Duration::ZERO,
    };
    netd.call(request, wait + Duration::from_secs(15))
        .unwrap_or_else(|message| err(ErrorCode::InvalidState, message))
}

/// Start the network helper for this daemon. The helper starts with the machines that already
/// hold a grant admitted, and the daemon answers peers' reads from its store.
fn start_net(
    shared: &Arc<Shared>,
    settings: &mut crate::netd_client::NetSettings,
) -> Option<NetGuard> {
    if let Ok(peers) = lock(&shared.store).peers_with_access() {
        for peer in peers {
            if !settings.allowed.contains(&peer) {
                settings.allowed.push(peer);
            }
        }
    }
    // Public relays are run by someone else and carry no promise of service: say so.
    for relay in settings
        .relays
        .iter()
        .filter(|r| r.contains(".n0.iroh.link"))
    {
        eprintln!("poimen: relay {relay} is a public relay for tests; run your own for real use");
    }
    let weak = Arc::downgrade(shared);
    let reads = Mutex::new(crate::PeerReads::new(
        &poimen_domain::topology::MachineId::local().to_string(),
    ));
    let answer: crate::netd_client::Answer = {
        let weak = weak.clone();
        Box::new(move |peer, operation| match weak.upgrade() {
            Some(shared) => lock(&reads).handle(&shared.store, peer, operation),
            None => poimen_protocol::v2::Reply::Error {
                code: "internal".into(),
                message: "the daemon is stopping".into(),
                decision: None,
            },
        })
    };
    let load: crate::netd_client::Load = Box::new(move || {
        let sessions = weak
            .upgrade()
            .map_or(0, |s| lock(&s.registry).sessions.len() as u32);
        // What admission works with: a container tells its own limit, not the machine it is on.
        // The peer reads a total of zero as unknown.
        let (total, available) = crate::admission::host::measure()
            .map_or((0, 0), |m| (m.total_bytes >> 20, m.available_bytes >> 20));
        (sessions, total, available)
    });
    // The door for terminals that peers watch, opened before the helper so it can use it at once.
    let door = open_terminal_door(shared, &shared.cfg.runtime_dir.clone(), settings.ssh_port);
    settings.door = door.as_ref().map(|d| d.config.clone());
    settings.client_door = Some(
        shared
            .cfg
            .runtime_dir
            .join("terminal-client.sock")
            .display()
            .to_string(),
    );
    match crate::netd_client::Netd::start(settings.clone(), answer, load) {
        Ok(netd) => {
            let _ = shared.netd.set(netd.clone());
            Some(NetGuard { netd, door })
        }
        Err(e) => {
            eprintln!("poimen network link not started: {e}");
            None
        }
    }
}

/// Stops the helper and closes the terminal door when the daemon's loop ends, however it ends.
struct NetGuard {
    netd: Arc<crate::netd_client::Netd>,
    door: Option<Door>,
}

impl Drop for NetGuard {
    fn drop(&mut self) {
        self.netd.stop();
        if let Some(door) = self.door.take() {
            door.close();
        }
    }
}

/// The daemon's side of terminals that peers watch: what `terminal_host` asks of the daemon.
struct DaemonTerminals {
    shared: Weak<Shared>,
}

/// How an external client is named to the terminal host, apart from any peer and from the
/// local `client:N` attachments.
const CLIENT: &str = "external:";

fn terminal_host(shared: &Arc<Shared>) -> Arc<crate::terminal_host::Host<DaemonTerminals>> {
    shared
        .terminals
        .get_or_init(|| {
            crate::terminal_host::Host::new(Arc::new(DaemonTerminals {
                shared: Arc::downgrade(shared),
            }))
        })
        .clone()
}

impl crate::terminal_host::Env for DaemonTerminals {
    fn access(
        &self,
        peer: &str,
        workspace: &str,
    ) -> io::Result<Option<poimen_protocol::terminal::Access>> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| io::Error::other("stopping"))?;
        if let Some(endpoint) = peer.strip_prefix(CLIENT) {
            return Ok(clients::terminal_access(&shared, endpoint, workspace));
        }
        lock(&shared.store).peer_terminal_access(peer, workspace)
    }

    fn epoch(&self) -> io::Result<u64> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| io::Error::other("stopping"))?;
        let store = lock(&shared.store);
        // Clients count too, and a lease that runs out moves nothing: look again every slot.
        let slot = clients::now() / clients::RECHECK_MS;
        Ok(store
            .peer_epoch()?
            .wrapping_mul(1_000_003)
            .wrapping_add(store.client_epoch().map_err(io::Error::other)?)
            .wrapping_mul(1_000_003)
            .wrapping_add(slot))
    }

    fn running(&self) -> Vec<crate::terminal_host::Whereabouts> {
        let Some(shared) = self.shared.upgrade() else {
            return Vec::new();
        };
        let reg = lock(&shared.registry);
        reg.sessions
            .iter()
            .filter(|(_, e)| e.child_pid.is_some() && !e.session.state().is_final())
            .filter_map(|(id, e)| {
                let t = e.topology.as_ref()?;
                Some(crate::terminal_host::Whereabouts {
                    target: id.to_string(),
                    workspace: t.workspace.to_string(),
                    tab: t.tab.to_string(),
                    pane: t.pane.to_string(),
                })
            })
            .collect()
    }

    fn resolve(&self, target: &str) -> Option<crate::terminal_host::Target> {
        let shared = self.shared.upgrade()?;
        let session: SessionId = target.parse().ok()?;
        let reg = lock(&shared.registry);
        let entry = reg.sessions.get(&session)?;
        if entry.child_pid.is_none() || entry.session.state().is_final() {
            return None;
        }
        Some(crate::terminal_host::Target {
            session,
            dir: entry.dir.clone(),
            workspace: entry.topology.as_ref()?.workspace.to_string(),
        })
    }

    fn grant_writer(&self, session: SessionId, peer: &str) -> io::Result<String> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| io::Error::other("stopping"))?;
        // A client's principal already says what it is.
        let actor = match peer.starts_with(CLIENT) {
            true => peer.to_owned(),
            false => format!("peer:{peer}"),
        };
        match handle_grant_access(&shared, session, &actor, AccessRoleInfo::Writer) {
            ResponseBody::AccessGranted { grant } => Ok(grant.grant_id),
            ResponseBody::Error { message, .. } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    }

    fn revoke_writer(&self, session: SessionId, grant_id: &str) {
        if let Some(shared) = self.shared.upgrade() {
            let _ = handle_revoke_access(&shared, session, grant_id);
        }
    }
}

/// The daemon's side of SSH tunnels that peers open: what `ssh_host` asks of the daemon.
struct DaemonSsh {
    shared: Weak<Shared>,
    port: Option<u16>,
}

impl crate::ssh_host::Env for DaemonSsh {
    fn granted(&self, peer: &str) -> io::Result<bool> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| io::Error::other("stopping"))?;
        lock(&shared.store).peer_ssh(peer)
    }

    fn epoch(&self) -> io::Result<u64> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| io::Error::other("stopping"))?;
        lock(&shared.store).peer_epoch()
    }

    fn port(&self) -> Option<u16> {
        self.port
    }
}

/// The socket peers' terminals come in through, and what stops it.
struct Door {
    config: poimen_protocol::netd::DoorConfig,
    stop: Arc<AtomicBool>,
    path: PathBuf,
}

impl Door {
    fn close(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Open `terminals.sock` in the runtime directory, with a secret only the helper is told. Each
/// connection starts with the secret and the peer's id, and then is one terminal's conversation.
fn open_terminal_door(
    shared: &Arc<Shared>,
    runtime_dir: &std::path::Path,
    ssh_port: Option<u16>,
) -> Option<Door> {
    use poimen_protocol::netd::{DoorHello, DoorKind};
    let path = runtime_dir.join("terminals.sock");
    let _ = std::fs::remove_file(&path);
    let listener = match std::os::unix::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("poimen: terminals from other machines are off: {e}");
            return None;
        }
    };
    let Ok(token) = crate::netd_client::random_hex(32) else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    if std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).is_err()
        || listener.set_nonblocking(true).is_err()
    {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let host = terminal_host(shared);
    let ssh = crate::ssh_host::Host::new(Arc::new(DaemonSsh {
        shared: Arc::downgrade(shared),
        port: ssh_port,
    }));
    let del_shared = Arc::downgrade(shared);
    let (expected, flag) = (token.clone(), stop.clone());
    let spawned = thread::Builder::new()
        .name("poimen-terminals".into())
        .spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let (host, ssh, del_shared, expected) = (
                            host.clone(),
                            ssh.clone(),
                            del_shared.clone(),
                            expected.clone(),
                        );
                        thread::spawn(move || {
                            let _ = conn.set_nonblocking(false);
                            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut reader = match conn.try_clone() {
                                Ok(r) => r,
                                Err(_) => return,
                            };
                            let hello: DoorHello = match read_frame(&mut reader) {
                                Ok(h) => h,
                                Err(_) => return,
                            };
                            // The secret, then a peer id that looks like one: nothing else gets in.
                            if hello.token != expected || !crate::valid_peer(&hello.peer) {
                                return;
                            }
                            let _ = conn.set_read_timeout(None);
                            match hello.kind {
                                DoorKind::Terminal => host.serve(&hello.peer, conn),
                                DoorKind::Ssh => ssh.serve(&hello.peer, conn),
                                DoorKind::Delegation => {
                                    if let Some(shared) = del_shared.upgrade() {
                                        delegation::serve(&shared, &hello.peer, conn);
                                    }
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            }
        });
    if spawned.is_err() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(Door {
        config: poimen_protocol::netd::DoorConfig {
            path: path.display().to_string(),
            token,
        },
        stop,
        path,
    })
}

fn peer_access(shared: &Shared, peer: Option<&str>, changed: u64) -> ResponseBody {
    let store = lock(&shared.store);
    let epoch = match store.peer_epoch() {
        Ok(epoch) => epoch,
        Err(e) => return err(ErrorCode::Internal, format!("cannot read peer access: {e}")),
    };
    match store.peer_access_rows(peer) {
        Ok(rows) => ResponseBody::PeerAccess {
            grants: rows
                .into_iter()
                .map(|g| PeerGrantInfo {
                    peer: g.peer,
                    workspace: g.workspace,
                    reads: g.reads.is_some(),
                    kinds: g.reads.unwrap_or_default(),
                    terminals: g.terminals,
                })
                .collect(),
            epoch,
            changed,
            ssh: store.peer_ssh_all(peer).unwrap_or_default(),
            quotas: store
                .peer_quotas_all(peer)
                .unwrap_or_default()
                .into_iter()
                .map(|q| PeerQuotaInfo {
                    peer: q.peer,
                    memory_mib: q.memory_mib,
                    max_sessions: q.max_sessions,
                })
                .collect(),
        },
        Err(e) => err(ErrorCode::Internal, format!("cannot list peer access: {e}")),
    }
}

fn handle_peer_grants(shared: &Shared, peer: Option<&str>, changed: u64) -> ResponseBody {
    peer_access(shared, peer, changed)
}

fn membership_conflict_block(shared: &Shared) -> Option<ResponseBody> {
    shared.netd.get().and_then(|n| n.membership_conflict()).map(|epoch| {
        err(
            ErrorCode::InvalidState,
            format!(
                "membership conflict at epoch {epoch}: new remote grants are blocked until resolved"
            ),
        )
    })
}

fn handle_peer_grant(
    shared: &Shared,
    peer: &str,
    workspace: &str,
    kinds: &[String],
) -> ResponseBody {
    if let Some(blocked) = membership_conflict_block(shared) {
        return blocked;
    }
    // Bind first: a guard in the `match` head would still be held when `peer_access` locks again.
    let granted = lock(&shared.store).grant_peer(peer, workspace, kinds);
    match granted {
        Ok(()) => {
            eprintln!("poimen peer access granted peer={peer} workspace={workspace}");
            // A granted peer may connect now, not only after a restart.
            if let Some(netd) = shared.netd.get() {
                netd.allow(peer);
            }
            peer_access(shared, Some(peer), 1)
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            err(ErrorCode::InvalidRequest, e.to_string())
        }
        Err(e) => err(
            ErrorCode::Internal,
            format!("cannot grant peer access: {e}"),
        ),
    }
}

/// A machine with no access left is disconnected, a moment later so that its open terminals can end
/// with their reason; the helper keeps the members of the network connected whatever happens here.
fn unwanted_soon(shared: &Arc<Shared>, netd: &Arc<crate::netd_client::Netd>, peer: &str) {
    let weak = Arc::downgrade(shared);
    let who = peer.to_owned();
    netd.revoke_soon(peer, move || {
        weak.upgrade()
            .is_some_and(|s| lock(&s.store).peer_has_access(&who).is_ok_and(|any| !any))
    });
}

/// Give a remote machine the terminals of a workspace, or take them back. Admits the machine now,
/// and a machine left with nothing is disconnected, as for a resource grant.
fn handle_peer_terminals(
    shared: &Arc<Shared>,
    peer: &str,
    workspace: &str,
    access: Option<poimen_protocol::terminal::Access>,
) -> ResponseBody {
    if access.is_some()
        && let Some(blocked) = membership_conflict_block(shared)
    {
        return blocked;
    }
    let set = lock(&shared.store).set_peer_terminals(peer, workspace, access);
    match set {
        Ok(()) => {
            eprintln!("poimen peer terminals peer={peer} workspace={workspace} access={access:?}");
            if let Some(netd) = shared.netd.get() {
                match access {
                    Some(_) => netd.allow(peer),
                    None => unwanted_soon(shared, netd, peer),
                }
            }
            peer_access(shared, Some(peer), 1)
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            err(ErrorCode::InvalidRequest, e.to_string())
        }
        Err(e) => err(
            ErrorCode::Internal,
            format!("cannot set terminal access: {e}"),
        ),
    }
}

/// Give a local client a one-use ticket to open a terminal on another machine. The client then
/// talks to the network helper's client door, not to this daemon.
fn handle_terminal_ticket(shared: &Shared, peer: &str) -> ResponseBody {
    if !crate::valid_peer(peer) {
        return err(ErrorCode::InvalidRequest, "invalid peer id");
    }
    let Some(netd) = shared.netd.get() else {
        return err(
            ErrorCode::InvalidState,
            "the network link is off: run `poimen mesh enable`, then restart the daemon",
        );
    };
    match netd.ticket(peer) {
        Some((path, ticket)) => ResponseBody::TerminalTicket { path, ticket },
        None => err(
            ErrorCode::InvalidState,
            "the network helper is not ready for terminals yet",
        ),
    }
}

/// Let a remote machine tunnel to this machine's `sshd`, or take that back. Admits the machine now,
/// and a machine left with nothing is disconnected, as for the other grants.
fn handle_peer_ssh(shared: &Shared, peer: &str, allow: bool) -> ResponseBody {
    if allow && let Some(blocked) = membership_conflict_block(shared) {
        return blocked;
    }
    let set = lock(&shared.store).set_peer_ssh(peer, allow);
    match set {
        Ok(()) => {
            eprintln!("poimen peer ssh peer={peer} allow={allow}");
            if let Some(netd) = shared.netd.get() {
                if allow {
                    netd.allow(peer);
                } else if lock(&shared.store)
                    .peer_has_access(peer)
                    .is_ok_and(|any| !any)
                {
                    netd.revoke(peer);
                }
            }
            peer_access(shared, Some(peer), 1)
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            err(ErrorCode::InvalidRequest, e.to_string())
        }
        Err(e) => err(ErrorCode::Internal, format!("cannot set ssh access: {e}")),
    }
}

/// Set or withdraw a remote machine's capacity quota on this host (P15a, #159). Local sessions
/// keep running untouched when a quota is changed or withdrawn.
fn handle_peer_quota(
    shared: &Shared,
    peer: &str,
    memory_mib: u64,
    max_sessions: u32,
) -> ResponseBody {
    if memory_mib > 0
        && let Some(blocked) = membership_conflict_block(shared)
    {
        return blocked;
    }
    let set = lock(&shared.store).set_peer_quota(peer, memory_mib, max_sessions);
    match set {
        Ok(()) => {
            eprintln!(
                "poimen peer quota peer={peer} memory_mib={memory_mib} max_sessions={max_sessions}"
            );
            if let Some(netd) = shared.netd.get() {
                if memory_mib > 0 {
                    netd.allow(peer);
                } else if lock(&shared.store)
                    .peer_has_access(peer)
                    .is_ok_and(|any| !any)
                {
                    netd.revoke(peer);
                }
            }
            peer_access(shared, Some(peer), 1)
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            err(ErrorCode::InvalidRequest, e.to_string())
        }
        Err(e) => err(ErrorCode::Internal, format!("cannot set peer quota: {e}")),
    }
}

fn handle_peer_revoke(shared: &Arc<Shared>, peer: &str, workspace: Option<&str>) -> ResponseBody {
    if !crate::valid_peer(peer) {
        return err(ErrorCode::InvalidRequest, "invalid peer id");
    }
    let revoked = lock(&shared.store).revoke_peer(peer, workspace);
    match revoked {
        Ok(removed) => {
            eprintln!("poimen peer access revoked peer={peer} removed={removed}");
            // A peer with nothing left to see is disconnected and no longer admitted.
            if let Some(netd) = shared.netd.get() {
                unwanted_soon(shared, netd, peer);
            }
            peer_access(shared, Some(peer), removed as u64)
        }
        Err(e) => err(
            ErrorCode::Internal,
            format!("cannot revoke peer access: {e}"),
        ),
    }
}

fn handle_list_access(shared: &Shared, session: SessionId) -> ResponseBody {
    if !lock(&shared.registry).sessions.contains_key(&session) {
        return err(
            ErrorCode::UnknownSession,
            format!("unknown session {session}"),
        );
    }
    match lock(&shared.store).list_grants(session) {
        Ok(grants) => ResponseBody::AccessList {
            grants: grants.iter().map(to_grant_info).collect(),
        },
        Err(e) => err(ErrorCode::Internal, format!("cannot list grants: {e}")),
    }
}

fn handle_send_message(
    shared: &Shared,
    workspace: WorkspaceId,
    from: PaneId,
    to: Option<PaneId>,
    kind: MessageKindInfo,
    payload: &str,
) -> ResponseBody {
    if let Err(e) = validate_message_scope(workspace, from, to) {
        return err(ErrorCode::PermissionDenied, e.to_string());
    }
    if let Err(e) = validate_payload(payload) {
        return err(ErrorCode::InvalidRequest, e.to_string());
    }
    match lock(&shared.store).send_message(workspace, from, to, from_kind_info(kind), payload) {
        Ok(message) => ResponseBody::MessageSent { message },
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_read_messages(
    shared: &Shared,
    workspace: WorkspaceId,
    pane: PaneId,
    unread_only: bool,
    limit: Option<u32>,
    cursor: Option<PageCursor>,
) -> ResponseBody {
    if pane.workspace() != workspace {
        return err(
            ErrorCode::PermissionDenied,
            format!(
                "pane {pane} in workspace {} cannot read messages from workspace {workspace}",
                pane.workspace()
            ),
        );
    }
    if cursor.is_some_and(|c| c.after == 0 || c.after >= c.through || c.through > i64::MAX as u64) {
        return err(ErrorCode::InvalidRequest, "invalid message cursor");
    }
    let mut page = Page::new();
    let result = lock(&shared.store).visit_messages(
        workspace,
        pane,
        unread_only,
        limit,
        cursor,
        |id, row| page.push(id, row),
    );
    match result {
        Ok(through) => page.finish(through, |messages, cursor| match cursor {
            Some(cursor) => ResponseBody::MessagesPage { messages, cursor },
            None => ResponseBody::Messages { messages },
        }),
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_ack_message(shared: &Shared, message_id: &str, pane: PaneId) -> ResponseBody {
    let parsed: MessageId = match message_id.parse() {
        Ok(m) => m,
        Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
    };
    match lock(&shared.store).ack_message(parsed, pane) {
        Ok(AckResult::Acked) => ResponseBody::MessageAcked {
            message_id: parsed.to_string(),
        },
        Ok(AckResult::NotFound) => err(
            ErrorCode::InvalidRequest,
            format!("unknown message {message_id}"),
        ),
        Ok(AckResult::ScopeDenied) => err(
            ErrorCode::PermissionDenied,
            format!("pane {pane} is not authorized to ack message {message_id}"),
        ),
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_register_wait(
    shared: &Shared,
    workspace: WorkspaceId,
    waiter: PaneId,
    awaited_raw: &[String],
    reason: &str,
) -> ResponseBody {
    if reason.trim().is_empty() {
        return err(ErrorCode::InvalidRequest, "wait reason must not be empty");
    }
    let mut awaited = Vec::with_capacity(awaited_raw.len());
    for raw in awaited_raw {
        match raw.parse::<PaneId>() {
            Ok(p) => awaited.push(p),
            Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
        }
    }
    if let Err(e) = validate_wait_scope(workspace, waiter, &awaited) {
        let code = match e {
            poimen_domain::bus::BusError::CrossWorkspaceScope { .. } => ErrorCode::PermissionDenied,
            _ => ErrorCode::InvalidRequest,
        };
        return err(code, e.to_string());
    }
    match lock(&shared.store).register_wait(workspace, waiter, &awaited, reason) {
        Ok(wait) => ResponseBody::WaitRegistered { wait },
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            err(ErrorCode::InvalidRequest, e.to_string())
        }
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_update_wait(
    shared: &Shared,
    wait_id: &str,
    status: WaitStatusInfo,
    outcome: &str,
) -> ResponseBody {
    let parsed: WaitId = match wait_id.parse() {
        Ok(w) => w,
        Err(e) => return err(ErrorCode::InvalidRequest, e.to_string()),
    };
    match lock(&shared.store).update_wait(parsed, status, outcome) {
        Ok(Some(wait)) => ResponseBody::WaitUpdated { wait },
        Ok(None) => err(ErrorCode::InvalidRequest, format!("unknown wait {wait_id}")),
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_list_waits(
    shared: &Shared,
    workspace: WorkspaceId,
    waiter: Option<PaneId>,
) -> ResponseBody {
    if let Some(w) = waiter
        && w.workspace() != workspace
    {
        return err(
            ErrorCode::PermissionDenied,
            format!("pane {w} cannot list waits in workspace {workspace}"),
        );
    }
    match lock(&shared.store).list_waits(workspace, waiter) {
        Ok(waits) => ResponseBody::Waits { waits },
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_register_agent(
    shared: &Shared,
    name: &str,
    session: SessionId,
    workspace: WorkspaceId,
    pane: PaneId,
    provider: Option<&str>,
    role: Option<&str>,
    model: Option<&str>,
    worktree_path: Option<&str>,
) -> ResponseBody {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return err(
            ErrorCode::InvalidRequest,
            format!("invalid agent name {name:?}; use 1..=64 letters, digits, '-' or '_'"),
        );
    }
    let registry = lock(&shared.registry);
    if pane.workspace() != workspace
        || !registry.sessions.get(&session).is_some_and(|entry| {
            !entry.session.state().is_final()
                && entry.child_pid.is_some()
                && entry
                    .topology
                    .as_ref()
                    .is_some_and(|t| t.pane == pane && t.workspace == workspace)
        })
    {
        return err(
            ErrorCode::PermissionDenied,
            "session does not belong to the specified live pane",
        );
    }
    match lock(&shared.store).register_agent(
        trimmed,
        session,
        workspace,
        pane,
        provider,
        role,
        model,
        worktree_path,
    ) {
        Ok(agent) => ResponseBody::AgentRegistered { agent },
        Err(RegisterAgentError::DuplicateName) => err(
            ErrorCode::InvalidRequest,
            format!("agent name {trimmed:?} already exists in workspace {workspace}"),
        ),
        Err(RegisterAgentError::Io(e)) => err(ErrorCode::Internal, e.to_string()),
    }
}

fn handle_list_agents(shared: &Shared, workspace: Option<WorkspaceId>) -> ResponseBody {
    match lock(&shared.store).list_agents(workspace) {
        Ok(agents) => ResponseBody::Agents { agents },
        Err(e) => err(ErrorCode::Internal, e.to_string()),
    }
}

/// Resolve scope from kernel process identity, never from client-provided environment
/// variables. External clients of the same authenticated owner can manage panes.
fn authorize_peer(
    shared: &Shared,
    lineage: &[u32],
    request: &RequestBody,
) -> Result<Option<WorkspaceId>, ()> {
    let spawn = matches!(
        request,
        RequestBody::Create { .. }
            | RequestBody::CreateAgent { .. }
            | RequestBody::CreateTab { .. }
            | RequestBody::CreateWorkspace
            | RequestBody::RegisterAgent { .. }
    );
    let Some(pane) = peer_pane(shared, lineage)? else {
        return Ok(None);
    };
    if matches!(request, RequestBody::Topic { .. })
        && lock(&shared.store).is_agent(pane).unwrap_or(true)
    {
        // Authenticated agents use Coordinate, which pins identity and run membership.
        return Err(());
    }
    if (spawn || matches!(request, RequestBody::Stop { .. }))
        && lock(&shared.store).is_agent(pane).unwrap_or(true)
    {
        let op = if spawn { "raw_create" } else { "raw_stop" };
        let _ = lock(&shared.store).audit_denial(Some(pane), op);
        eprintln!("poimen denied operation={op} actor={pane}");
        return Err(());
    }
    let allowed = allowed_for_pane(
        pane,
        request,
        |id| {
            lock(&shared.registry)
                .sessions
                .get(&id)?
                .topology
                .as_ref()
                .map(|t| t.pane)
        },
        |id| {
            lock(&shared.store)
                .get_wait(id)
                .ok()
                .flatten()
                .map(|wait| wait.waiter)
        },
    );
    if !allowed {
        return Err(());
    }
    Ok(Some(pane.workspace()))
}

fn pid_reused(pid: u32, recorded_birth: Option<&str>) -> bool {
    let Some(recorded) = recorded_birth else {
        return false;
    };
    poimen_local::process_birth(pid).is_ok_and(|live| live != recorded)
}

/// Every request uses the same publication barrier. Until the binding is visible,
/// any new client could be the PTY child. After binding, only descendants of that
/// holder must wait. An external operator can still inspect an uncertain start.
fn peer_pane(shared: &Shared, lineage: &[u32]) -> Result<Option<PaneId>, ()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut reg = lock(&shared.registry);
    loop {
        if let Some(entry) = lineage.iter().find_map(|id| {
            reg.sessions.values().rev().find(|e| {
                e.child_pid == Some(*id)
                    && !(e.session.state().is_final() && pid_reused(*id, e.child_birth.as_deref()))
            })
        }) {
            let Some(topo) = entry.topology.as_ref() else {
                return Err(());
            };
            if entry.session.state().is_final() {
                return Err(());
            }
            return Ok(Some(topo.pane));
        }
        let mut pending = false;
        for entry in reg.sessions.values() {
            if entry.holder.as_ref().is_some_and(|p| {
                lineage[1..].contains(&p.pid)
                    && !(entry.session.state().is_final()
                        && pid_reused(p.pid, Some(p.birth.as_str())))
            }) {
                // A holder ancestor alone never grants a pane or operator authority.
                if entry.child_pid.is_some() || entry.session.state().is_final() {
                    return Err(());
                }
                pending = true;
            } else if entry.holder.is_none()
                && entry.child_pid.is_none()
                && !entry.session.state().is_final()
            {
                pending = true;
            }
        }
        if !pending {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(());
        }
        (reg, _) = shared
            .identity_ready
            .wait_timeout(reg, remaining)
            .unwrap_or_else(|e| e.into_inner());
    }
}

fn allowed_for_pane(
    pane: PaneId,
    request: &RequestBody,
    session_pane: impl FnOnce(SessionId) -> Option<PaneId>,
    wait_owner: impl FnOnce(WaitId) -> Option<PaneId>,
) -> bool {
    let own = |workspace: &WorkspaceId, claimed: &PaneId| {
        *workspace == pane.workspace() && *claimed == pane
    };
    match request {
        RequestBody::Create { workspace, tab, .. }
        | RequestBody::CreateAgent { workspace, tab, .. } => {
            workspace.is_none_or(|w| w == pane.workspace())
                && tab.is_none_or(|t| t.workspace() == pane.workspace())
        }
        RequestBody::CapacityTask { workspace, action } => *workspace==pane.workspace() && matches!(**action, poimen_protocol::capacity::TaskAction::Show{..}),
        RequestBody::CreateTab { workspace } => *workspace == pane.workspace(),
        RequestBody::ResolvePane { pane: target } => target.workspace() == pane.workspace(),
        RequestBody::ListAgents { workspace } => workspace.is_none_or(|ws| ws == pane.workspace()),
        // These views are filtered before serialization, including continuation requests.
        RequestBody::List | RequestBody::ListAfter { .. } | RequestBody::ListLabels => true,
        RequestBody::ListTopology { cursor } => {
            cursor.is_none_or(|c| c.last.workspace == pane.workspace())
        }
        RequestBody::Stop { session }
        | RequestBody::Inspect { session }
        | RequestBody::Attach { session }
        | RequestBody::Detach { session }
        | RequestBody::ListAccess { session } => {
            session_pane(*session).is_some_and(|target| target.workspace() == pane.workspace())
        }
        RequestBody::PolicyProbe { .. } => true,
        RequestBody::SendMessage {
            workspace,
            from,
            kind,
            ..
        } => own(workspace, from) && *kind != MessageKindInfo::System,
        RequestBody::ReadMessages {
            workspace,
            pane: claimed,
            ..
        }
        | RequestBody::ReadMessagesAfter {
            workspace,
            pane: claimed,
            ..
        } => own(workspace, claimed),
        RequestBody::AckMessage { pane: claimed, .. } => *claimed == pane,
        RequestBody::RegisterWait {
            workspace, waiter, ..
        } => own(workspace, waiter),
        RequestBody::ListWaits { workspace, waiter } => {
            *workspace == pane.workspace() && waiter.is_none_or(|w| w == pane)
        }
        RequestBody::ResolveWait { wait_id, .. } | RequestBody::CancelWait { wait_id, .. } => {
            wait_id.parse().ok().and_then(wait_owner) == Some(pane)
        }
        RequestBody::GrantAccess { .. }
        | RequestBody::RevokeAccess { .. }
        // Giving a remote machine access is the operator's call, never an agent's.
        // It covers the sessions of every workspace.
        | RequestBody::Resources
        | RequestBody::PeerGrant { .. }
        | RequestBody::PeerTerminals { .. }
        | RequestBody::PeerSsh { .. }
        | RequestBody::PeerQuota { .. }
        | RequestBody::TerminalTicket { .. }
        | RequestBody::PeerRevoke { .. }
        | RequestBody::PeerGrants { .. }
        | RequestBody::MeshCreate { .. }
        | RequestBody::MeshInvite { .. }
        | RequestBody::MeshJoin { .. }
        | RequestBody::MeshRemove { .. }
        | RequestBody::MeshStatus
        | RequestBody::MeshFleet
        | RequestBody::MeshPair
        | RequestBody::MeshPending
        | RequestBody::MeshApprove { .. }
        | RequestBody::MeshDeny { .. }
        // Approving code to run is the operator's call too.
        | RequestBody::PluginList
        | RequestBody::PluginEnable { .. }
        | RequestBody::PluginDisable { .. }
        | RequestBody::PluginReload { .. }
        | RequestBody::PluginNotices { .. }
        | RequestBody::WorktreeScriptsList { .. }
        | RequestBody::WorktreeScriptApprove { .. }
        | RequestBody::WorktreeScriptRevoke { .. }
        | RequestBody::WorktreeScriptRun { .. }
        | RequestBody::PrFeedbackWatch { .. }
        | RequestBody::PrFeedbackStatus { .. }
        | RequestBody::PrFeedbackSetAutoSend { .. }
        | RequestBody::PrFeedbackPoll { .. }
        | RequestBody::PrFeedbackSendDraft { .. }
        | RequestBody::IssuePreview { .. }
        | RequestBody::IssueStartThread { .. }
        | RequestBody::IssueMutate { .. }
        | RequestBody::SetLabel { .. }
        | RequestBody::CloseEmpty { .. }
        | RequestBody::CreateWorkspace
        // Only the person at a client looks at a terminal; an agent cannot clear it for them.
        | RequestBody::MarkSeen { .. } => false,
        // Handshake and authenticated coordination have separate checks.
        RequestBody::Hello { .. } | RequestBody::Coordinate { .. } => false,
        RequestBody::Backlog { .. } | RequestBody::EventRun { .. } => false,
        RequestBody::Topic { action } => match action.workspace() {
            Some(ws) => ws == pane.workspace(),
            None => true,
        },
        RequestBody::RegisterAgent {
            workspace,
            pane: claimed,
            session,
            ..
        } => own(workspace, claimed) && session_pane(*session) == Some(pane),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn close_empty_checks_scope_membership_and_persistence() {
        use poimen_protocol::TopologyEntry;
        let runtime = std::env::temp_dir().join(format!("pm-{}", Uuid::now_v7()));
        std::fs::create_dir(&runtime).unwrap();
        let store = Mutex::new(Store::open(&runtime).unwrap());
        let mut reg = Registry {
            next_id: 1,
            topology: Topology::new(
                poimen_domain::topology::MachineId::local(),
                Default::default(),
            ),
            sessions: BTreeMap::new(),
        };
        let (workspace, tab) = reg.topology.ensure_default_target();
        let other = reg.topology.allocate_workspace();
        let second = reg.topology.allocate_tab(workspace).unwrap();
        let target = TopologyEntry {
            workspace,
            tab: None,
        };
        let req = RequestBody::CloseEmpty {
            target,
            tabs: vec![tab.to_string()],
        };
        assert!(!allowed_for_pane(
            PaneId::new(workspace, 1),
            &req,
            |_| None,
            |_| None
        ));
        let labels = [
            ("w1", "ws", "one"),
            ("w1:t1", "w1:t", "first"),
            ("w1:t2", "w1:t", "second"),
            ("w2", "ws", "two"),
        ];
        for (id, scope, name) in labels {
            assert!(lock(&store).set_label(id, scope, Some(name)).unwrap());
        }
        assert!(matches!(
            handle_close_empty(&mut reg, &store, &runtime, target, vec![tab.to_string()]),
            ResponseBody::Error { .. }
        ));
        assert_eq!(lock(&store).list_labels().unwrap().len(), 4);
        let one = TopologyEntry {
            workspace,
            tab: Some(tab),
        };
        assert!(matches!(
            handle_close_empty(&mut reg, &store, &runtime, one, vec![tab.to_string()]),
            ResponseBody::Closed { .. }
        ));
        assert_eq!(lock(&store).list_labels().unwrap().len(), 3);
        assert!(reg.topology.workspaces()[&workspace].contains(&second));
        assert!(matches!(
            handle_close_empty(&mut reg, &store, &runtime, target, vec![second.to_string()]),
            ResponseBody::Closed { .. }
        ));
        assert_eq!(
            lock(&store).list_labels().unwrap(),
            BTreeMap::from([(other.to_string(), "two".into())])
        );
        let (_, _, mut restored, _) =
            reconcile_sessions(&runtime, crate::current_uid().unwrap(), &lock(&store)).unwrap();
        assert_eq!(restored.workspaces(), reg.topology.workspaces());
        assert!(!restored.workspaces().contains_key(&workspace));
        assert!(restored.allocate_workspace() > other);
        drop(store);
        std::fs::remove_dir_all(crate::store::state_db_path(&runtime).parent().unwrap()).unwrap();
        std::fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn an_agent_pane_can_never_manage_peer_access() {
        let me: PaneId = "w1:p1".parse().unwrap();
        let peer = "a".repeat(64);
        for request in [
            RequestBody::PeerGrant {
                peer: peer.clone(),
                workspace: "w1".into(),
                kinds: vec![],
            },
            RequestBody::PeerRevoke {
                peer: peer.clone(),
                workspace: None,
            },
            RequestBody::PeerTerminals {
                peer: peer.clone(),
                workspace: "w1".into(),
                access: Some(poimen_protocol::terminal::Access::Write),
            },
            RequestBody::PeerSsh {
                peer: peer.clone(),
                allow: true,
            },
            RequestBody::PeerQuota {
                peer: peer.clone(),
                memory_mib: 512,
                max_sessions: 2,
            },
            RequestBody::PeerGrants { peer: None },
        ] {
            assert!(
                !allowed_for_pane(me, &request, |_| None, |_| None),
                "{request:?}"
            );
        }
    }

    #[test]
    fn pane_scope_binds_senders_recipients_and_wait_owners() {
        let me: PaneId = "w1:p1".parse().unwrap();
        let other: PaneId = "w1:p2".parse().unwrap();
        let foreign: PaneId = "w2:p1".parse().unwrap();
        let send = |from: PaneId| RequestBody::SendMessage {
            workspace: from.workspace(),
            from,
            to: None,
            kind: MessageKindInfo::Brief,
            payload: "ok".into(),
        };
        assert!(allowed_for_pane(me, &send(me), |_| None, |_| None));
        for claimed in [other, foreign] {
            assert!(!allowed_for_pane(me, &send(claimed), |_| None, |_| None));
            assert!(!allowed_for_pane(
                me,
                &RequestBody::AckMessage {
                    message_id: "m1".into(),
                    pane: claimed
                },
                |_| None,
                |_| None
            ));
        }
        for request in [
            RequestBody::ResolveWait {
                wait_id: "wait1".into(),
                summary: "done".into(),
            },
            RequestBody::CancelWait {
                wait_id: "wait1".into(),
                reason: "stop".into(),
            },
        ] {
            assert!(allowed_for_pane(me, &request, |_| None, |_| Some(me)));
            assert!(!allowed_for_pane(me, &request, |_| None, |_| Some(other)));
            assert!(!allowed_for_pane(me, &request, |_| None, |_| None));
        }
    }

    #[test]
    fn pid_reused_distinguishes_live_process_birth_from_dead_or_matching_pid() {
        let me = std::process::id();
        let birth = poimen_local::process_birth(me).unwrap();
        assert!(!pid_reused(me, Some(&birth)));
        assert!(!pid_reused(me, None));
        assert!(pid_reused(me, Some("0:0")));
    }

    #[test]
    fn an_agent_pane_can_never_approve_or_run_worktree_scripts() {
        let me: PaneId = "w1:p1".parse().unwrap();
        for request in [
            RequestBody::WorktreeScriptsList { cwd: "/tmp".into() },
            RequestBody::WorktreeScriptApprove {
                cwd: "/tmp".into(),
                kind: "setup".into(),
                fingerprint: None,
            },
            RequestBody::WorktreeScriptRevoke {
                cwd: "/tmp".into(),
                kind: "setup".into(),
            },
            RequestBody::WorktreeScriptRun {
                cwd: "/tmp".into(),
                worktree: "/tmp".into(),
                kind: "setup".into(),
                workspace: None,
                tab: None,
            },
            RequestBody::PrFeedbackWatch {
                thread_uid: "01900000-0000-7000-8000-000000000001".into(),
                pr_url: "https://github.com/poimEngine/poimen/pull/1".into(),
                poll_interval_secs: None,
            },
            RequestBody::PrFeedbackSetAutoSend {
                thread_uid: "01900000-0000-7000-8000-000000000001".into(),
                enabled: true,
                max_auto_sends: Some(3),
            },
            RequestBody::PrFeedbackSendDraft {
                thread_uid: "01900000-0000-7000-8000-000000000001".into(),
                dedup_key: "check:abc:ci:failure".into(),
            },
            RequestBody::IssuePreview {
                issue_url: "https://github.com/poimEngine/poimen/issues/1".into(),
                role: "coder".into(),
                worktree: "/tmp".into(),
                instructions: None,
            },
            RequestBody::IssueStartThread {
                workspace: "w1".parse().unwrap(),
                issue_url: "https://github.com/poimEngine/poimen/issues/1".into(),
                role: "coder".into(),
                worktree: "/tmp".into(),
                reviewed_digest: "deadbeef".into(),
                allow_duplicate: false,
                instructions: None,
                vendor: "codex".into(),
            },
            RequestBody::IssueMutate {
                issue_url: "https://github.com/poimEngine/poimen/issues/1".into(),
                action: "close".into(),
                value: None,
                confirm_token: None,
            },
        ] {
            assert!(
                !allowed_for_pane(me, &request, |_| None, |_| None),
                "agent pane must never call {request:?}"
            );
        }
    }
}
