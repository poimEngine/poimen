//! Shared authenticated coordination service. Only the stdio frontend speaks MCP.
use super::*;
use crate::store::evidence::Exchange;
use poimen_domain::bus::Requirement;
use poimen_protocol::coordination::Coordination;
use serde_json::{Value, json};
use std::time::Instant;

const MAX_ACTIVE: usize = 4;
const MAX_DEPTH: u8 = 3;

pub(super) struct CoordErr {
    code: ErrorCode,
    message: String,
}

impl From<ErrorCode> for CoordErr {
    fn from(code: ErrorCode) -> Self {
        Self {
            code,
            message: "coordination request rejected".into(),
        }
    }
}

impl CoordErr {
    fn with_msg(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

type Result<T> = std::result::Result<T, CoordErr>;

fn storage(error: io::Error) -> CoordErr {
    CoordErr::from(match error.kind() {
        io::ErrorKind::InvalidData => ErrorCode::InvalidEvidence,
        io::ErrorKind::AlreadyExists => ErrorCode::IdempotencyConflict,
        io::ErrorKind::InvalidInput => ErrorCode::InvalidRequest,
        _ => ErrorCode::Internal,
    })
}

pub(super) fn handle(
    shared: &Shared,
    conn: &UnixStream,
    lineage: &[u32],
    action: Coordination,
) -> ResponseBody {
    let actor = peer_pane(shared, lineage).ok().flatten();
    let result = actor
        .ok_or_else(|| CoordErr::from(ErrorCode::PermissionDenied))
        .and_then(|pane| execute(shared, conn, pane, action));
    match result {
        Ok(data) => ResponseBody::Coordination { data },
        Err(e) => {
            if e.code == ErrorCode::PermissionDenied {
                let _ = lock(&shared.store).audit_denial(actor, "coordination");
                eprintln!("poimen denied operation=coordination actor={actor:?}");
            }
            err(e.code, e.message)
        }
    }
}

fn slots(shared: &Shared, scope: &Scope) -> Result<usize> {
    let reg = lock(&shared.registry);
    let family = lock(&shared.store).family(&scope.root).map_err(storage)?;
    let active = reg
        .sessions
        .iter()
        .filter(|(id, e)| !e.session.state().is_final() && family.contains(&id.to_string()))
        .count();
    Ok(MAX_ACTIVE.saturating_sub(active))
}

fn execute(
    shared: &Shared,
    conn: &UnixStream,
    pane: PaneId,
    action: Coordination,
) -> Result<Value> {
    use Coordination::*;
    let ws = pane.workspace();
    let (session, attempt) = lock(&shared.registry)
        .sessions
        .iter()
        .find_map(|(&id, e)| {
            e.topology
                .as_ref()
                .filter(|t| t.pane == pane && !e.session.state().is_final())
                .and_then(|_| e.attempt.map(|attempt| (id, attempt)))
        })
        .ok_or(ErrorCode::PermissionDenied)?;
    let scope = lock(&shared.store)
        .scope(pane, session, attempt)
        .map_err(storage)?
        .ok_or(ErrorCode::PermissionDenied)?;
    if !matches!(
        action,
        Identity {}
            | TaskContext {}
            | TopicPublish { .. }
            | TopicPoll { .. }
            | TopicAck { .. }
            | ReportBlocked { .. }
            | ReportDone { .. }
    ) && lock(&shared.store).is_bound_pane(pane).map_err(storage)?
    {
        return Err(CoordErr::with_msg(
            ErrorCode::PermissionDenied,
            "Tool outside the reviewed binding",
        ));
    }
    let peer = |target: &str| -> Result<PaneId> {
        let target = target.strip_prefix('@').unwrap_or(target);
        let agents = lock(&shared.store).list_agents(Some(ws)).map_err(storage)?;
        agents
            .iter()
            .find(|a| a.name == target || a.pane.to_string() == target)
            .map(|a| a.pane)
            .filter(|p| *p != pane && p.workspace() == ws)
            .ok_or_else(|| CoordErr::from(ErrorCode::PermissionDenied))
    };
    match action {
        Identity {} => Ok(
            json!({"name":scope.policy.name,"role":scope.policy.role,"workspace":ws.to_string(),
            "session":session.to_string(),"attempt_uid":attempt.to_string(),"pane":pane.to_string(),"depth":scope.depth,
            "can_spawn":scope.policy.can_spawn && !scope.policy.read_only && scope.depth<MAX_DEPTH,
            "permission_ceiling":scope.policy.permission_ceiling,"read_only":scope.policy.read_only}),
        ),
        Capacity {} => Ok(
            json!({"max_depth":MAX_DEPTH,"max_active":MAX_ACTIVE,"depth":scope.depth,
            "slots":if scope.policy.can_spawn && !scope.policy.read_only && scope.depth<MAX_DEPTH {slots(shared,&scope)?} else {0},
            "policy":shared.governor.name()}),
        ),
        Fleet {} => {
            let quotas: Vec<_> = lock(&shared.store)
                .peer_quotas_all(None)
                .map_err(storage)?
                .into_iter()
                .map(|q| {
                    json!({
                        "peer": q.peer,
                        "memory_mib": q.memory_mib,
                        "max_sessions": q.max_sessions,
                    })
                })
                .collect();
            let Some(netd) = shared.netd.get() else {
                return Ok(json!({
                    "network_enabled": false,
                    "local_id": null,
                    "machines": [],
                    "local_offered_quotas": quotas,
                }));
            };
            let machines = match netd.call(RequestBody::MeshFleet, Duration::from_secs(5)) {
                Ok(ResponseBody::MeshFleet { rows }) => rows,
                Ok(ResponseBody::Error { code, .. }) => return Err(code.into()),
                Ok(_) => return Err(ErrorCode::Internal.into()),
                Err(_) => return Err(ErrorCode::InvalidState.into()),
            };
            Ok(json!({
                "network_enabled": true,
                "local_id": netd.id(),
                "machines": machines,
                "local_offered_quotas": quotas,
            }))
        }
        List {} => {
            let agents = lock(&shared.store).list_agents(Some(ws)).map_err(storage)?;
            let reg = lock(&shared.registry);
            let visible: Vec<_> = agents
                .iter()
                .map(|a| {
                    json!({"name":a.name,"role":a.role,"pane":a.pane.to_string(),
                "state":reg.sessions.get(&a.session).map(|s|StateInfo::from(s.session.state()))})
                })
                .collect();
            Ok(json!({"agents":visible}))
        }
        Send {
            target,
            kind,
            payload,
        } => {
            let to = peer(&target)?;
            let kind = match kind.as_str() {
                "brief" => MessageKindInfo::Brief,
                "question" => MessageKindInfo::Question,
                "update" => MessageKindInfo::Update,
                "system" => return Err(ErrorCode::PermissionDenied.into()),
                _ => return Err(ErrorCode::InvalidRequest.into()),
            };
            match handle_send_message(shared, ws, pane, Some(to), kind, &payload) {
                ResponseBody::MessageSent { message } => Ok(json!({"message":message})),
                ResponseBody::Error { code, .. } => Err(code.into()),
                _ => Err(ErrorCode::Internal.into()),
            }
        }
        Inbox { unread, cursor } => {
            let cursor = cursor
                .map(|value| {
                    let (after, through) =
                        value.split_once(':').ok_or(ErrorCode::InvalidRequest)?;
                    Ok::<_, ErrorCode>(PageCursor {
                        after: after.parse().map_err(|_| ErrorCode::InvalidRequest)?,
                        through: through.parse().map_err(|_| ErrorCode::InvalidRequest)?,
                    })
                })
                .transpose()?;
            match handle_read_messages(shared, ws, pane, unread, None, cursor) {
                ResponseBody::Messages { messages } => {
                    Ok(json!({"messages":messages,"cursor":null}))
                }
                ResponseBody::MessagesPage { messages, cursor } => Ok(
                    json!({"messages":messages,"cursor":format!("{}:{}",cursor.after,cursor.through)}),
                ),
                ResponseBody::Error { code, .. } => Err(code.into()),
                _ => Err(ErrorCode::Internal.into()),
            }
        }
        Ack { message_id } => match handle_ack_message(shared, &message_id, pane) {
            ResponseBody::MessageAcked { message_id } => Ok(json!({"message_id":message_id})),
            ResponseBody::Error { code, .. } => Err(code.into()),
            _ => Err(ErrorCode::Internal.into()),
        },
        Waits {} => {
            let waits = lock(&shared.store)
                .list_waits(ws, Some(pane))
                .map_err(storage)?;
            Ok(json!({"waits":waits}))
        }
        Cancel { wait_id } => {
            let id = wait_id.parse().map_err(|_| ErrorCode::InvalidRequest)?;
            let store = lock(&shared.store);
            let wait = store
                .get_wait(id)
                .map_err(storage)?
                .filter(|w| w.waiter == pane)
                .ok_or(ErrorCode::PermissionDenied)?;
            if wait.status != WaitStatusInfo::Pending {
                return Err(ErrorCode::InvalidState.into());
            }
            let wait = store
                .update_wait(id, WaitStatusInfo::Canceled, "canceled")
                .map_err(storage)?;
            shared.result_ready.notify_all();
            Ok(json!({"wait":wait}))
        }
        Deliver {
            target,
            key,
            payload,
        } => {
            let recipient = peer(&target)?;
            validate_payload(&payload).map_err(|_| ErrorCode::InvalidRequest)?;
            let data = lock(&shared.store)
                .exchange(pane, recipient, &key, Exchange::Deliver(&payload))
                .map_err(storage)?;
            shared.result_ready.notify_all();
            Ok(data)
        }
        Submit {
            target,
            key,
            input_revision,
            format,
            sha256,
            payload,
        } => {
            let recipient = peer(&target)?;
            let spec = Requirement {
                input_revision: &input_revision,
                format: &format,
            };
            let data = lock(&shared.store)
                .exchange(
                    pane,
                    recipient,
                    &key,
                    Exchange::Submit {
                        spec,
                        attempt,
                        payload: &payload,
                        sha256: &sha256,
                    },
                )
                .map_err(storage)?;
            shared.result_ready.notify_all();
            Ok(data)
        }
        Read { target, key } => {
            let producer = peer(&target)?;
            lock(&shared.store)
                .exchange(producer, pane, &key, Exchange::Read)
                .map_err(storage)
        }
        Wait {
            target,
            key,
            timeout_ms,
        } => wait(
            shared,
            conn,
            pane,
            peer(&target)?,
            &key,
            timeout_ms,
            Exchange::Wait,
        ),
        Expect {
            target,
            key,
            input_revision,
            format,
            timeout_ms,
        } => {
            let spec = Requirement {
                input_revision: &input_revision,
                format: &format,
            };
            wait(
                shared,
                conn,
                pane,
                peer(&target)?,
                &key,
                timeout_ms,
                Exchange::Expect(spec),
            )
        }
        Delegate {
            name,
            role,
            task,
            machine: Some(machine),
            memory_mib,
        } => delegate_remote(shared, pane, scope, name, role, task, machine, memory_mib),
        Delegate {
            name,
            role,
            task,
            machine: None,
            ..
        } => delegate(shared, conn, pane, scope, name, role, task),
        RemoteStatus { assignment_uid } => remote_status(shared, pane, assignment_uid),
        RemoteCancel {
            assignment_uid,
            reason,
        } => remote_cancel(shared, pane, assignment_uid, reason),
        action @ (TopicList { .. }
        | TopicCreate { .. }
        | TopicPublish { .. }
        | TopicSubscribe { .. }
        | TopicPoll { .. }
        | TopicAck { .. }
        | TopicReplay { .. }
        | TopicGroups { .. }) => {
            super::topics::handle_agent(shared, pane, attempt, &scope.policy.name, action)
                .map_err(|(code, msg)| CoordErr::with_msg(code, msg))
        }
        action @ (TaskContext {} | ReportBlocked { .. } | ReportDone { .. }) => {
            super::event_runs::agent(shared, pane, attempt, action)
                .map_err(|(code, msg)| CoordErr::with_msg(code, msg))
        }
        TaskList {
            state,
            include_archived,
        } => {
            let ws = pane.workspace().to_string();
            lock(&shared.store)
                .list_tasks(&ws, state.as_deref(), include_archived.unwrap_or(false))
                .map_err(|e| CoordErr::with_msg(ErrorCode::InvalidRequest, e.to_string()))
        }
        TaskShow { task_id } => {
            let ws = pane.workspace().to_string();
            lock(&shared.store)
                .show_task(&ws, &task_id)
                .map_err(|e| CoordErr::with_msg(ErrorCode::InvalidRequest, e.to_string()))
        }
        TaskUpdate {
            task_id,
            check_criteria,
            uncheck_criteria,
            add_subtasks,
            toggle_subtasks,
            state,
            reason,
            link_pr,
        } => {
            if scope.policy.read_only || scope.policy.permission_ceiling == "deny" {
                return Err(CoordErr::with_msg(
                    ErrorCode::PermissionDenied,
                    "read-only or deny-ceiling role cannot update tasks",
                ));
            }
            if state
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("archived"))
            {
                return Err(CoordErr::with_msg(
                    ErrorCode::PermissionDenied,
                    "only operators may archive tasks",
                ));
            }
            let ws = pane.workspace().to_string();
            let prs: Vec<String> = link_pr.into_iter().collect();
            lock(&shared.store)
                .update_task(
                    &ws,
                    &task_id,
                    None,
                    None,
                    None,
                    check_criteria.as_deref().unwrap_or(&[]),
                    uncheck_criteria.as_deref().unwrap_or(&[]),
                    add_subtasks.as_deref().unwrap_or(&[]),
                    toggle_subtasks.as_deref().unwrap_or(&[]),
                    &[],
                    state,
                    reason,
                    &[],
                    &prs,
                    false,
                )
                .map_err(|e| CoordErr::with_msg(ErrorCode::InvalidRequest, e.to_string()))
        }
        RunChecks {
            command,
            cwd,
            timeout_ms,
            max_output_bytes,
        } => super::checks::handle_agent(
            shared,
            pane,
            &scope,
            command,
            cwd,
            timeout_ms,
            max_output_bytes,
        )
        .map_err(|(code, msg)| CoordErr::with_msg(code, msg)),
    }
}

fn wait(
    shared: &Shared,
    conn: &UnixStream,
    pane: PaneId,
    producer: PaneId,
    key: &str,
    timeout_ms: u32,
    action: Exchange<'_>,
) -> Result<Value> {
    if timeout_ms > 3000 {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
    let mut store = lock(&shared.store);
    let mut data = store
        .exchange(producer, pane, key, action)
        .map_err(storage)?;
    while data["wait"]["status"] == "pending" {
        if poimen_local::disconnected(conn).unwrap_or(true) {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let slice = left.min(Duration::from_millis(100));
        (store, _) = shared
            .result_ready
            .wait_timeout(store, slice)
            .unwrap_or_else(|e| e.into_inner());
        data = store
            .exchange(producer, pane, key, Exchange::Read)
            .map_err(storage)?;
    }
    Ok(data)
}

fn family_gate(shared: &Shared, root: &str) -> Arc<Mutex<()>> {
    let mut gates = lock(&shared.delegating);
    gates.retain(|_, weak| weak.strong_count() > 0);
    if let Some(gate) = gates.get(root).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(root.to_owned(), Arc::downgrade(&gate));
    gate
}

fn delegate(
    shared: &Shared,
    conn: &UnixStream,
    pane: PaneId,
    parent: Scope,
    name: String,
    role_name: String,
    task: String,
) -> Result<Value> {
    use poimen_config::{PermissionCeiling, config_root, validate_slug};
    if !parent.policy.can_spawn || parent.depth >= MAX_DEPTH || parent.policy.read_only {
        return Err(ErrorCode::PermissionDenied.into());
    }
    validate_slug(&name).map_err(|_| ErrorCode::InvalidRequest)?;
    validate_payload(&task).map_err(|_| ErrorCode::InvalidRequest)?;
    let gate = family_gate(shared, &parent.root);
    let _gate = gate.try_lock().map_err(|_| ErrorCode::ResourceCapacity)?;
    if slots(shared, &parent)? == 0 {
        return Err(ErrorCode::ResourceCapacity.into());
    }
    let ws = pane.workspace();
    if lock(&shared.store)
        .list_agents(Some(ws))
        .map_err(storage)?
        .iter()
        .any(|a| a.name == name)
    {
        return Err(ErrorCode::IdempotencyConflict.into());
    }
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|_| ErrorCode::InvalidState)?;
    let cwd = PathBuf::from(&parent.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(ErrorCode::InvalidState.into());
    }
    let project = cwd.join(".poimen/config.toml");
    let cfg = poimen_config::load(&root, Some(&project), shared.cfg.owner_uid)
        .map_err(|_| ErrorCode::InvalidState)?
        .config;
    let mut role = cfg
        .roles
        .get(&role_name)
        .cloned()
        .ok_or(ErrorCode::InvalidRequest)?;
    let ceiling = PermissionCeiling::parse_str(&parent.policy.permission_ceiling)
        .ok_or(ErrorCode::PermissionDenied)?;
    role.permission_ceiling = role.permission_ceiling.min(ceiling);
    role.read_only_default |= parent.policy.read_only;
    role.can_spawn &= parent.policy.can_spawn && parent.depth + 1 < MAX_DEPTH;
    // A simulator family stays offline. A real family uses the operator's configured provider.
    let provider = parent
        .policy
        .provider
        .as_deref()
        .ok_or(ErrorCode::PermissionDenied)?;
    let vendor = cfg
        .vendors
        .get(provider)
        .filter(|v| v.available())
        .ok_or(ErrorCode::PermissionDenied)?;
    // Inherit the parent's account so a default change never silently switches a
    // running family to another account, and a delegated role cannot switch accounts
    // without user authorization (#474). When the parent had no recorded account,
    // resolve the user's workspace preference / provider default.
    let ws_str = ws.to_string();
    let account = poimen_config::accounts::resolve(
        &root,
        provider,
        parent.policy.account.as_deref(),
        Some(&ws_str),
    )
    .map_err(|code| CoordErr::with_msg(ErrorCode::PermissionDenied, code))?;
    if let Some(acct) = &account {
        poimen_config::accounts::account_env(acct)
            .map_err(|code| CoordErr::with_msg(ErrorCode::PermissionDenied, code))?;
    }
    let account_out = account
        .as_ref()
        .map(|a| json!({ "id": a.id, "alias": a.alias }));
    let plan = crate::adapters::Plan::check(&cfg, &role, provider, false)
        .map_err(|_| ErrorCode::InvalidRequest)?
        .with_account(account);
    if !plan.injects_instructions() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let model = role
        .model
        .clone()
        .filter(|_| role.vendor == provider)
        .or_else(|| vendor.default_model.clone());
    let mut args = vendor.args.clone();
    if let (Some(flag), Some(model)) = (&vendor.model_flag, &model) {
        args.extend([flag.clone(), model.clone()]);
    }
    let worktree = if role.worktree {
        crate::adapters::maybe_create_git_worktree(&cwd, &name)
            .map_err(|_| ErrorCode::InvalidState)?
    } else {
        None
    };
    // A launch that fails after creating the worktree must not leave it behind. Git keeps
    // any worktree or branch that holds work.
    let abandon = || {
        if let Some((path, branch)) = &worktree {
            let _ = crate::adapters::discard_unused_worktree(path, branch);
        }
    };
    let worktree_dir = worktree.as_ref().map(|(path, _)| path.as_path());
    let effective_cwd = worktree_dir.unwrap_or(&cwd);
    let prepared = plan
        .prepare(
            &shared.cfg.runtime_dir,
            Some(&root),
            Some(effective_cwd),
            worktree_dir,
            &name,
            model.as_deref(),
            vendor.command.clone(),
            args,
            Some(&task),
        )
        .map_err(|_| {
            abandon();
            ErrorCode::InvalidState
        })?;
    let scope = Scope {
        policy: prepared.policy,
        root: parent.root,
        depth: parent.depth + 1,
        cwd: effective_cwd.display().to_string(),
    };
    match handle_create(
        shared,
        conn,
        &prepared.launch.program,
        &prepared.launch.args,
        Some(&scope.cwd),
        Some(ws),
        None,
        None,
        &prepared.env,
        Some(&scope),
        true, // the role comes from the daemon's own configuration
        None,
    ) {
        ResponseBody::Created { info } => {
            let mut out = json!({"name":name,"role":role.name,"session":info.id.to_string(),
            "pane":info.topology.map(|t|t.pane.to_string()),"depth":scope.depth,"can_spawn":scope.policy.can_spawn,
            "permission_ceiling":role.permission_ceiling.as_str()});
            if let Some(acct) = account_out {
                out["account"] = acct;
            }
            Ok(out)
        }
        ResponseBody::Error { code, .. } => {
            if code != ErrorCode::AmbiguousRecovery {
                let _ = std::fs::remove_dir_all(&prepared.directory);
                abandon();
            }
            Err(code.into())
        }
        _ => {
            let _ = std::fs::remove_dir_all(&prepared.directory);
            abandon();
            Err(ErrorCode::Internal.into())
        }
    }
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn origin_machine_id(shared: &Shared) -> poimen_domain::topology::MachineId {
    shared
        .netd
        .get()
        .and_then(|n| n.id())
        .and_then(|id| poimen_domain::topology::MachineId::parse(&id).ok())
        .unwrap_or_else(poimen_domain::topology::MachineId::local)
}

fn resolve_online_peer(shared: &Shared, query: &str) -> Result<String> {
    let q = query.trim().to_ascii_lowercase();
    if q.len() < 4 || !q.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CoordErr::with_msg(
            ErrorCode::InvalidRequest,
            "machine must be a hex peer ID or prefix of at least 4 hex characters",
        ));
    }
    let netd = shared.netd.get().ok_or_else(|| {
        CoordErr::with_msg(
            ErrorCode::InvalidState,
            "network link is off: enable [mesh] before delegating remotely",
        )
    })?;
    let rows = match netd.call(RequestBody::MeshFleet, Duration::from_secs(5)) {
        Ok(ResponseBody::MeshFleet { rows }) => rows,
        Ok(ResponseBody::Error { code, message }) => return Err(CoordErr::with_msg(code, message)),
        _ => {
            return Err(CoordErr::with_msg(
                ErrorCode::InvalidState,
                "cannot query mesh fleet",
            ));
        }
    };
    let matches: Vec<_> = rows
        .into_iter()
        .filter(|r| r.id.to_ascii_lowercase().starts_with(&q))
        .collect();
    match matches.as_slice() {
        [] => Err(CoordErr::with_msg(
            ErrorCode::InvalidRequest,
            format!("no mesh peer matching {query:?} in fleet"),
        )),
        [one] if one.state != "online" => Err(CoordErr::with_msg(
            ErrorCode::InvalidState,
            format!(
                "target machine {} is {} (must be online)",
                one.id, one.state
            ),
        )),
        [one] => Ok(one.id.clone()),
        _ => Err(CoordErr::with_msg(
            ErrorCode::InvalidRequest,
            format!("ambiguous peer prefix {query:?}; supply more hex characters"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn delegate_remote(
    shared: &Shared,
    pane: PaneId,
    parent: Scope,
    name: String,
    role_name: String,
    task: String,
    machine_query: String,
    memory_mib: Option<u64>,
) -> Result<Value> {
    use crate::store::assignments::{AssignmentOffer, ClaimAssignment, DEFAULT_CLAIM_TTL_MS};
    use poimen_config::validate_slug;
    use poimen_protocol::delegation::{DEFAULT_REMOTE_MEMORY_MIB, DelegationRequest};

    if !parent.policy.can_spawn || parent.depth >= MAX_DEPTH || parent.policy.read_only {
        return Err(ErrorCode::PermissionDenied.into());
    }
    validate_slug(&name).map_err(|_| ErrorCode::InvalidRequest)?;
    validate_payload(&task).map_err(|_| ErrorCode::InvalidRequest)?;
    let mem_mib = memory_mib.unwrap_or(DEFAULT_REMOTE_MEMORY_MIB);
    if mem_mib == 0 {
        return Err(CoordErr::with_msg(
            ErrorCode::InvalidRequest,
            "memory_mib must be > 0",
        ));
    }
    let target_peer = resolve_online_peer(shared, &machine_query)?;
    let authority_a = origin_machine_id(shared);
    let ws = pane.workspace();
    let run_uid = uuid::Uuid::now_v7();
    let node_uid = uuid::Uuid::now_v7();
    let assignment_uid = uuid::Uuid::now_v7();
    let attempt_uid = uuid::Uuid::now_v7();
    let launch_req_id = uuid::Uuid::now_v7();
    let now_ms = now_epoch_ms();

    // 1. Offer + claim on origin A (fenced, single active assignment per node).
    let claimed = {
        let mut store = lock(&shared.store);
        store
            .offer_assignment(
                &parent.policy.name,
                uuid::Uuid::now_v7(),
                &authority_a,
                AssignmentOffer {
                    uid: assignment_uid,
                    workspace: ws.to_string(),
                    name: name.clone(),
                    run_uid,
                    node_uid,
                    target: target_peer.clone(),
                    memory_bytes: mem_mib.saturating_mul(1024 * 1024),
                    cpu_millis: 1000,
                    input_revision: Some("remote-v1".into()),
                },
            )
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("offer failed: {e:?}")))?;
        store
            .claim_assignment(
                &target_peer,
                uuid::Uuid::now_v7(),
                &authority_a,
                ClaimAssignment {
                    uid: assignment_uid,
                    requester_peer: target_peer.clone(),
                    expected_version: 1,
                    attempt_uid,
                    claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                    now_ms,
                },
            )
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("claim failed: {e:?}")))?
    };

    let request = DelegationRequest::Launch {
        assignment_uid,
        attempt_uid,
        fence: claimed.fence,
        request_id: launch_req_id,
        workspace: ws.to_string(),
        name,
        role: role_name,
        task,
        memory_mib: mem_mib,
        permission_ceiling: parent.policy.permission_ceiling,
        read_only: parent.policy.read_only,
    };
    launch_remote(
        &shared.store,
        &authority_a,
        &target_peer,
        claimed.resource_version,
        &request,
        delegation::open_peer(shared, &target_peer),
    )
}

// The only message authorizing a spawn is StartPermit. Never hold the store across I/O.
fn launch_remote(
    store: &Mutex<Store>,
    authority: &poimen_domain::topology::MachineId,
    target: &str,
    expected_version: u64,
    request: &poimen_protocol::delegation::DelegationRequest,
    stream: std::result::Result<impl io::Read + io::Write, String>,
) -> Result<Value> {
    use crate::store::assignments::{CancelAssignment, CommitStart};
    use poimen_protocol::delegation::{DelegationReply, DelegationRequest, LaunchId, StartPermit};
    let (assignment_uid, attempt_uid, fence, request_id, name, role) = match request {
        DelegationRequest::Launch {
            assignment_uid,
            attempt_uid,
            fence,
            request_id,
            name,
            role,
            ..
        } => (
            *assignment_uid,
            *attempt_uid,
            *fence,
            *request_id,
            name,
            role,
        ),
        DelegationRequest::LibraryContextLaunch {
            scope,
            fence,
            request_id,
            name,
            ..
        }
        | DelegationRequest::ContextLaunch {
            scope,
            fence,
            request_id,
            name,
            ..
        } => (
            scope.assignment,
            scope.attempt,
            *fence,
            *request_id,
            name,
            &scope.role,
        ),
        _ => return Err(ErrorCode::InvalidRequest.into()),
    };
    let launch = LaunchId {
        assignment_uid,
        attempt_uid,
        fence,
        request_id,
    };
    let prepare = || -> Result<_> {
        let mut stream = stream.map_err(|m| CoordErr::with_msg(ErrorCode::InvalidState, m))?;
        write_frame(&mut stream, request).map_err(|_| {
            CoordErr::with_msg(ErrorCode::InvalidState, "cannot send launch preparation")
        })?;
        match read_frame::<_, DelegationReply>(&mut stream) {
            Ok(DelegationReply::Prepared { launch: ready }) if ready == launch => (),
            Ok(DelegationReply::Refused { code, message }) => {
                let mapped = match code.as_str() {
                    "zero_quota" | "forbidden" => ErrorCode::PermissionDenied,
                    "quota_sessions" | "quota_memory" | "capacity_wait" => {
                        ErrorCode::ResourceCapacity
                    }
                    "conflict" => ErrorCode::IdempotencyConflict,
                    "invalid_request" => ErrorCode::InvalidRequest,
                    _ => ErrorCode::InvalidState,
                };
                return Err(CoordErr::with_msg(mapped, format!("{code}: {message}")));
            }
            _ => {
                return Err(CoordErr::with_msg(
                    ErrorCode::InvalidState,
                    "unconfirmed launch preparation; check both daemon versions",
                ));
            }
        }
        let mut db = lock(store);
        if let DelegationRequest::ContextLaunch { scope, .. }
        | DelegationRequest::LibraryContextLaunch { scope, .. } = request
        {
            db.authorized_context(target, scope)
                .map_err(|_| ErrorCode::PermissionDenied)?;
            if let Some(owner) = db
                .flow_owner_for_context(scope.attempt)
                .map_err(|_| ErrorCode::Internal)?
            {
                let ticket = owner.parse().map_err(|_| ErrorCode::Internal)?;
                if !db
                    .flow_remote_launch_live(ticket)
                    .map_err(|_| ErrorCode::Internal)?
                {
                    return Err(ErrorCode::PermissionDenied.into());
                }
            }
        }
        db.commit_assignment_start(
            target,
            request_id,
            authority,
            CommitStart {
                uid: assignment_uid,
                requester_peer: target.to_owned(),
                expected_version,
                attempt_uid,
                fence,
                now_ms: now_epoch_ms(),
            },
        )
        .map_err(|e| {
            CoordErr::with_msg(
                ErrorCode::InvalidState,
                format!("commit_start failed: {e:?}"),
            )
        })?;
        Ok(stream)
    };
    let mut stream = prepare().inspect_err(|_| {
        // CAS against the claim version only. Never cancel a later commit on an I/O error.
        let _ = lock(store).request_assignment_cancel(
            "coord-remote-abort",
            Uuid::now_v7(),
            authority,
            CancelAssignment {
                uid: assignment_uid,
                expected_version,
                reason: "prepare_failed".into(),
                now_ms: now_epoch_ms(),
            },
        );
    })?;
    let uncertain = |detail: &str| {
        CoordErr::with_msg(
            ErrorCode::AmbiguousRecovery,
            format!(
                "{detail}; assignment_uid={assignment_uid} is committed; use remote-status or remote-cancel --assignment-uid {assignment_uid} before delegating again"
            ),
        )
    };
    write_frame(&mut stream, &StartPermit { committed: launch })
        .map_err(|_| uncertain("unconfirmed permit delivery"))?;
    match read_frame::<_, DelegationReply>(&mut stream) {
        Ok(DelegationReply::Launched {
            assignment_uid: a,
            attempt_uid: t,
            fence: f,
            session_id,
            pane_id,
            workspace,
        }) if (a, t, f) == (assignment_uid, attempt_uid, fence) => Ok(json!({
            "remote": true, "machine": target, "name": name, "role": role,
            "assignment_uid": assignment_uid, "attempt_uid": attempt_uid, "fence": fence,
            "session": session_id, "pane": pane_id, "workspace": workspace, "phase":"committed",
        })),
        Ok(DelegationReply::Refused { code, .. }) => Err(uncertain(&code)),
        _ => Err(uncertain("unconfirmed remote start")),
    }
}

fn remote_status(shared: &Shared, pane: PaneId, assignment_uid_str: String) -> Result<Value> {
    let assignment_uid: uuid::Uuid = assignment_uid_str.parse().map_err(|_| {
        CoordErr::with_msg(ErrorCode::InvalidRequest, "invalid assignment_uid UUID")
    })?;
    remote_status_workspace(shared, &pane.workspace().to_string(), assignment_uid)
}

pub(super) fn remote_status_workspace(
    shared: &Shared,
    workspace: &str,
    assignment_uid: Uuid,
) -> Result<Value> {
    use crate::store::results::{AcceptRemoteResult, sha256_hex};
    use poimen_protocol::delegation::{DelegationReply, DelegationRequest};
    let authority_a = origin_machine_id(shared);
    let (rec, protected) = {
        let store = lock(&shared.store);
        let rec = store
            .assignment_claim_record(assignment_uid)
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("lookup failed: {e:?}")))?
            .ok_or_else(|| {
                CoordErr::with_msg(ErrorCode::InvalidRequest, "unknown assignment_uid")
            })?;
        let doc = store
            .resource(assignment_uid)
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("read failed: {e:?}")))?;
        if doc.workspace != workspace {
            return Err(ErrorCode::PermissionDenied.into());
        }
        let protected = doc
            .spec
            .get("input_revision")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("context-v1:"));
        (rec, protected)
    };
    let (Some(attempt_uid), Some(fence)) = (rec.attempt_uid, rec.fence) else {
        return Ok(json!({
            "assignment_uid": assignment_uid.to_string(),
            "machine": rec.destination,
            "phase": rec.phase.as_str(),
            "state": rec.phase.as_str(),
        }));
    };

    // If A already accepted and acked the receipt for this (attempt_uid, fence), return it cleanly.
    if let Ok(Some(existing)) = lock(&shared.store).result_receipt(attempt_uid, fence)
        && existing.ack_confirmed
    {
        return Ok(json!({
            "assignment_uid": assignment_uid.to_string(),
            "attempt_uid": attempt_uid.to_string(),
            "fence": fence,
            "machine": rec.destination,
            "phase": "closed",
            "state": "finished",
            "result_uid": existing.result_uid.to_string(),
            "sha256": existing.digest,
            "ack_confirmed": true,
        }));
    }

    let reply = delegation::call_peer(
        shared,
        &rec.destination,
        &DelegationRequest::Status {
            assignment_uid,
            attempt_uid,
            fence,
        },
    )
    .map_err(|m| CoordErr::with_msg(ErrorCode::InvalidState, m))?;

    if let DelegationReply::Status {
        assignment_uid: a,
        attempt_uid: t,
        fence: f,
        ..
    } = &reply
        && (*a, *t, *f) != (assignment_uid, attempt_uid, fence)
    {
        return Err(ErrorCode::InvalidEvidence.into());
    }
    match reply {
        DelegationReply::Status {
            state,
            session_id,
            result_uid: Some(result_uid),
            result_sha256: Some(expected_sha),
            result_payload: Some(payload_text),
            ..
        } => {
            if sha256_hex(payload_text.as_bytes()) != expected_sha {
                return Err(CoordErr::with_msg(
                    ErrorCode::InvalidEvidence,
                    "remote result payload digest mismatch",
                ));
            }
            let acceptance = lock(&shared.store)
                .accept_remote_result(
                    "coord-remote-status",
                    uuid::Uuid::now_v7(),
                    &authority_a,
                    AcceptRemoteResult {
                        result_uid,
                        assignment_uid,
                        source_peer: rec.destination.clone(),
                        attempt_uid,
                        fence,
                        artifact_ref: format!(
                            "remote-output:{}",
                            session_id.as_deref().unwrap_or("unknown")
                        ),
                        expected_sha256: expected_sha.clone(),
                        payload: payload_text.as_bytes().to_vec(),
                        wait_id: None,
                        now_ms: now_epoch_ms(),
                    },
                )
                .map_err(|e| {
                    CoordErr::with_msg(
                        ErrorCode::InvalidEvidence,
                        format!("accept_remote_result failed: {e:?}"),
                    )
                })?;

            // Send idempotent ack_result back to B.
            let ack_ok = matches!(
                delegation::call_peer(
                    shared,
                    &rec.destination,
                    &DelegationRequest::AckResult {
                        result_uid,
                        attempt_uid,
                        fence,
                        sha256: expected_sha.clone(),
                        request_id: acceptance.receipt.ack_request_id,
                    },
                ),
                Ok(DelegationReply::ResultAcked {
                    result_uid:r, attempt_uid:t, fence:f, sha256, resource_version
                }) if (r,t,f)==(result_uid,attempt_uid,fence) && sha256==expected_sha
                    && lock(&shared.store).mark_result_ack_confirmed(attempt_uid,fence,resource_version).is_ok()
            );
            Ok(json!({
                "assignment_uid": assignment_uid.to_string(),
                "attempt_uid": attempt_uid.to_string(),
                "fence": fence,
                "machine": rec.destination,
                "phase": "closed",
                "state": state,
                "session": session_id,
                "result_uid": result_uid.to_string(),
                "sha256": expected_sha,
                "payload": (!protected).then_some(payload_text),
                "ack_confirmed": ack_ok,
            }))
        }
        DelegationReply::Status {
            state, session_id, ..
        } => Ok(json!({
            "assignment_uid": assignment_uid.to_string(),
            "attempt_uid": attempt_uid.to_string(),
            "fence": fence,
            "machine": rec.destination,
            "phase": rec.phase.as_str(),
            "state": state,
            "session": session_id,
        })),
        DelegationReply::Refused { code, message } => Err(CoordErr::with_msg(
            ErrorCode::InvalidState,
            format!("{code}: {message}"),
        )),
        _ => Err(CoordErr::with_msg(
            ErrorCode::Internal,
            "unexpected status reply from peer",
        )),
    }
}

fn remote_cancel(
    shared: &Shared,
    pane: PaneId,
    assignment_uid_str: String,
    reason: Option<String>,
) -> Result<Value> {
    assignment_cancel(shared, pane.workspace(), assignment_uid_str, reason)
}

pub(super) fn assignment_cancel(
    shared: &Shared,
    workspace: WorkspaceId,
    assignment_uid_str: String,
    reason: Option<String>,
) -> Result<Value> {
    use crate::store::assignments::{AckAssignmentStop, AssignmentPhase, CancelAssignment};
    use poimen_protocol::delegation::{DelegationReply, DelegationRequest};

    let assignment_uid: uuid::Uuid = assignment_uid_str.parse().map_err(|_| {
        CoordErr::with_msg(ErrorCode::InvalidRequest, "invalid assignment_uid UUID")
    })?;
    let authority_a = origin_machine_id(shared);
    let reason = reason.unwrap_or_else(|| "agent_cancelled".into());

    let (rec, cur_ver) = {
        let store = lock(&shared.store);
        let rec = store
            .assignment_claim_record(assignment_uid)
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("lookup failed: {e:?}")))?
            .ok_or_else(|| {
                CoordErr::with_msg(ErrorCode::InvalidRequest, "unknown assignment_uid")
            })?;
        let doc = store
            .resource(assignment_uid)
            .map_err(|e| CoordErr::with_msg(ErrorCode::Internal, format!("read failed: {e:?}")))?;
        if doc.workspace != workspace.to_string() {
            return Err(ErrorCode::PermissionDenied.into());
        }
        (rec, doc.resource_version)
    };

    let cancel_ver = if rec.phase == AssignmentPhase::CancelPending {
        cur_ver
    } else if rec.phase == AssignmentPhase::Closed {
        return Ok(json!({
            "assignment_uid": assignment_uid.to_string(),
            "machine": rec.destination,
            "phase": "closed",
            "stopped": false,
        }));
    } else {
        let out = lock(&shared.store)
            .request_assignment_cancel(
                "coord-remote-cancel",
                uuid::Uuid::now_v7(),
                &authority_a,
                CancelAssignment {
                    uid: assignment_uid,
                    expected_version: cur_ver,
                    reason: reason.clone(),
                    now_ms: now_epoch_ms(),
                },
            )
            .map_err(|e| {
                CoordErr::with_msg(ErrorCode::InvalidState, format!("cancel failed: {e:?}"))
            })?;
        if out.phase == AssignmentPhase::Closed {
            return Ok(json!({
                "assignment_uid": assignment_uid.to_string(),
                "machine": rec.destination,
                "phase": "closed",
                "stopped": false,
            }));
        }
        out.resource_version
    };

    let (Some(attempt_uid), Some(fence)) = (rec.attempt_uid, rec.fence) else {
        return Ok(json!({
            "assignment_uid": assignment_uid.to_string(),
            "machine": rec.destination,
            "phase": "cancel_pending",
            "stopped": false,
        }));
    };

    let reply = delegation::call_peer(
        shared,
        &rec.destination,
        &DelegationRequest::Cancel {
            assignment_uid,
            attempt_uid,
            fence,
            reason,
        },
    )
    .map_err(|m| CoordErr::with_msg(ErrorCode::InvalidState, m))?;

    match reply {
        DelegationReply::Cancelled {
            assignment_uid: a,
            attempt_uid: t,
            fence: f,
            stopped: true,
        } if (a, t, f) == (assignment_uid, attempt_uid, fence) => {
            lock(&shared.store)
                .acknowledge_assignment_stop(
                    &rec.destination,
                    uuid::Uuid::now_v7(),
                    &authority_a,
                    AckAssignmentStop {
                        uid: assignment_uid,
                        requester_peer: rec.destination.clone(),
                        expected_version: cancel_ver,
                        attempt_uid,
                        fence,
                        now_ms: now_epoch_ms(),
                    },
                )
                .map_err(|_| {
                    CoordErr::with_msg(
                        ErrorCode::AmbiguousRecovery,
                        "cannot record stop acknowledgement; retry remote-cancel",
                    )
                })?;
            Ok(json!({
                "assignment_uid": assignment_uid.to_string(),
                "attempt_uid": attempt_uid.to_string(),
                "fence": fence,
                "machine": rec.destination,
                "phase": "closed",
                "stopped": true,
            }))
        }
        DelegationReply::Refused { code, message } => Err(CoordErr::with_msg(
            ErrorCode::InvalidState,
            format!("{code}: {message}"),
        )),
        _ => Err(CoordErr::with_msg(
            ErrorCode::Internal,
            "unexpected cancel reply from peer",
        )),
    }
}

pub(super) fn context_status(
    shared: &Shared,
    s: &poimen_protocol::v2::context::Scope,
) -> std::result::Result<(), &'static str> {
    remote_status_workspace(shared, &s.workspace, s.assignment)
        .map(|_| ())
        .map_err(|_| "context_status_unavailable")
}

pub(super) fn context_launch(
    shared: &Shared,
    s: &poimen_protocol::v2::context::Scope,
    confirm: &str,
    ceiling: &str,
    node: Option<poimen_protocol::library_mesh::NodeRef>,
    ticket: Option<Uuid>,
) -> std::result::Result<(), (&'static str, String)> {
    use crate::store::assignments::{AssignmentOffer, ClaimAssignment, DEFAULT_CLAIM_TTL_MS};
    use poimen_protocol::delegation::{DEFAULT_REMOTE_MEMORY_MIB, DelegationRequest};
    let authority = origin_machine_id(shared);
    let failure = |code: &'static str| (code, code.to_string());
    if authority.as_str() != s.origin
        || resolve_online_peer(shared, &s.machine).ok().as_ref() != Some(&s.machine)
    {
        return Err(failure("peer_offline"));
    }
    let mut revision = format!("context-v1:{}", s.manifest_sha256);
    if let Some(reference) = node.as_ref() {
        if !poimen_protocol::library_mesh::revision_id(&reference.revision)
            || !poimen_protocol::library_mesh::valid_name(&reference.node)
        {
            return Err(failure("invalid_request"));
        }
        let key = reference.scope.key().map_err(failure)?;
        revision.push_str(&format!(
            ":flow:{key}:{}:{}",
            reference.revision, reference.node
        ));
    }
    let name = format!("context-{}", s.attempt);
    let claimed = {
        let mut store = lock(&shared.store);
        let owner = store
            .flow_owner_for_context(s.attempt)
            .map_err(|_| failure("internal"))?;
        if owner != ticket.map(|t| t.to_string()) {
            return Err(failure("forbidden"));
        }
        if let Some(t) = ticket {
            let eligible: bool = store
                .flow_remote_launch_live(t)
                .map_err(|_| failure("internal"))?;
            if !eligible {
                return Err(failure("cancelled"));
            }
        }
        if node.is_some()
            && let Some(claim) = store
                .assignment_claim_record(s.assignment)
                .map_err(|_| failure("internal"))?
        {
            let previous = store
                .resource(s.assignment)
                .map_err(|_| failure("internal"))?;
            let context = store.context(s.attempt).map_err(failure)?;
            if claim.attempt_uid == Some(s.attempt)
                && claim.destination == s.machine
                && previous.spec.get("input_revision").and_then(Value::as_str) == Some(&revision)
                && crate::store::context::digest(s).map_err(failure)? == confirm
                && context.state == "approved"
                && claim.phase.as_str() == "committed"
            {
                return Ok(());
            }
            return Err(failure("conflict"));
        }
        store.approve_context(s, confirm).map_err(failure)?;
        store
            .offer_assignment(
                "thread-context",
                Uuid::now_v7(),
                &authority,
                AssignmentOffer {
                    uid: s.assignment,
                    workspace: s.workspace.clone(),
                    name: name.clone(),
                    run_uid: Uuid::now_v7(),
                    node_uid: Uuid::now_v7(),
                    target: s.machine.clone(),
                    memory_bytes: DEFAULT_REMOTE_MEMORY_MIB << 20,
                    cpu_millis: 1000,
                    input_revision: Some(revision),
                },
            )
            .map_err(|e| failure(e.code()))?;
        store
            .claim_assignment(
                &s.machine,
                Uuid::now_v7(),
                &authority,
                ClaimAssignment {
                    uid: s.assignment,
                    requester_peer: s.machine.clone(),
                    expected_version: 1,
                    attempt_uid: s.attempt,
                    claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                    now_ms: now_epoch_ms(),
                },
            )
            .map_err(|e| failure(e.code()))?
    };
    let request = if let Some(node) = node {
        DelegationRequest::LibraryContextLaunch {
            node,
            scope: Box::new(s.clone()),
            fence: claimed.fence,
            request_id: s.attempt,
            name,
            permission_ceiling: ceiling.into(),
        }
    } else {
        DelegationRequest::ContextLaunch {
            scope: Box::new(s.clone()),
            fence: claimed.fence,
            request_id: Uuid::now_v7(),
            name,
            permission_ceiling: ceiling.into(),
        }
    };
    launch_remote(
        &shared.store,
        &authority,
        &s.machine,
        claimed.resource_version,
        &request,
        delegation::open_peer(shared, &s.machine),
    )
    .map(|_| ())
    .map_err(|e| {
        let code = match e.code {
            ErrorCode::AmbiguousRecovery => "ambiguous_recovery",
            ErrorCode::ResourceCapacity => "resource_capacity",
            ErrorCode::PermissionDenied => "forbidden",
            _ if e.message.starts_with("malformed:")
                || e.message.starts_with("context_incompatible:") =>
            {
                "context_incompatible"
            }
            _ => "context_launch_failed",
        };
        (code, e.message)
    })
}

#[cfg(test)]
mod launch_tests;
