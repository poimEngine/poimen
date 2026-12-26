//! Shared authenticated coordination service. Only the stdio frontend speaks MCP.
use super::*;
use crate::store::evidence::Exchange;
use poimen_domain::bus::Requirement;
use poimen_protocol::coordination::Coordination;
use serde_json::{Value, json};
use std::time::Instant;

const MAX_ACTIVE: usize = 4;
const MAX_DEPTH: u8 = 3;
type Result<T> = std::result::Result<T, ErrorCode>;

fn storage(error: io::Error) -> ErrorCode {
    match error.kind() {
        io::ErrorKind::InvalidData => ErrorCode::InvalidEvidence,
        io::ErrorKind::AlreadyExists => ErrorCode::IdempotencyConflict,
        io::ErrorKind::InvalidInput => ErrorCode::InvalidRequest,
        _ => ErrorCode::Internal,
    }
}

pub(super) fn handle(
    shared: &Shared,
    conn: &UnixStream,
    lineage: &[u32],
    action: Coordination,
) -> ResponseBody {
    let actor = peer_pane(shared, lineage).ok().flatten();
    let result = actor
        .ok_or(ErrorCode::PermissionDenied)
        .and_then(|pane| execute(shared, conn, pane, action));
    match result {
        Ok(data) => ResponseBody::Coordination { data },
        Err(code) => {
            if code == ErrorCode::PermissionDenied {
                let _ = lock(&shared.store).audit_denial(actor, "coordination");
                eprintln!("poimen denied operation=coordination actor={actor:?}");
            }
            err(code, "coordination request rejected")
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
    let peer = |target: &str| -> Result<PaneId> {
        let target = target.strip_prefix('@').unwrap_or(target);
        let agents = lock(&shared.store).list_agents(Some(ws)).map_err(storage)?;
        agents
            .iter()
            .find(|a| a.name == target || a.pane.to_string() == target)
            .map(|a| a.pane)
            .filter(|p| *p != pane && p.workspace() == ws)
            .ok_or(ErrorCode::PermissionDenied)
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
                Ok(ResponseBody::Error { code, .. }) => return Err(code),
                Ok(_) => return Err(ErrorCode::Internal),
                Err(_) => return Err(ErrorCode::InvalidState),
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
                "system" => return Err(ErrorCode::PermissionDenied),
                _ => return Err(ErrorCode::InvalidRequest),
            };
            match handle_send_message(shared, ws, pane, Some(to), kind, &payload) {
                ResponseBody::MessageSent { message } => Ok(json!({"message":message})),
                ResponseBody::Error { code, .. } => Err(code),
                _ => Err(ErrorCode::Internal),
            }
        }
        Inbox { unread, cursor } => {
            let cursor = cursor
                .map(|value| {
                    let (after, through) =
                        value.split_once(':').ok_or(ErrorCode::InvalidRequest)?;
                    Ok(PageCursor {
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
                ResponseBody::Error { code, .. } => Err(code),
                _ => Err(ErrorCode::Internal),
            }
        }
        Ack { message_id } => match handle_ack_message(shared, &message_id, pane) {
            ResponseBody::MessageAcked { message_id } => Ok(json!({"message_id":message_id})),
            ResponseBody::Error { code, .. } => Err(code),
            _ => Err(ErrorCode::Internal),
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
                return Err(ErrorCode::InvalidState);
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
        Delegate { name, role, task } => delegate(shared, conn, pane, scope, name, role, task),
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
        return Err(ErrorCode::InvalidRequest);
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
        return Err(ErrorCode::PermissionDenied);
    }
    validate_slug(&name).map_err(|_| ErrorCode::InvalidRequest)?;
    validate_payload(&task).map_err(|_| ErrorCode::InvalidRequest)?;
    let gate = family_gate(shared, &parent.root);
    let _gate = gate.try_lock().map_err(|_| ErrorCode::ResourceCapacity)?;
    if slots(shared, &parent)? == 0 {
        return Err(ErrorCode::ResourceCapacity);
    }
    let ws = pane.workspace();
    if lock(&shared.store)
        .list_agents(Some(ws))
        .map_err(storage)?
        .iter()
        .any(|a| a.name == name)
    {
        return Err(ErrorCode::IdempotencyConflict);
    }
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|_| ErrorCode::InvalidState)?;
    let cwd = PathBuf::from(&parent.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(ErrorCode::InvalidState);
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
    let plan = crate::adapters::Plan::check(&cfg, &role, provider, false)
        .map_err(|_| ErrorCode::InvalidRequest)?;
    if !plan.injects_instructions() {
        return Err(ErrorCode::InvalidRequest);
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
    ) {
        ResponseBody::Created { info } => Ok(
            json!({"name":name,"role":role.name,"session":info.id.to_string(),
            "pane":info.topology.map(|t|t.pane.to_string()),"depth":scope.depth,"can_spawn":scope.policy.can_spawn,
            "permission_ceiling":role.permission_ceiling.as_str()}),
        ),
        ResponseBody::Error { code, .. } => {
            if code != ErrorCode::AmbiguousRecovery {
                let _ = std::fs::remove_dir_all(&prepared.directory);
                abandon();
            }
            Err(code)
        }
        _ => {
            let _ = std::fs::remove_dir_all(&prepared.directory);
            abandon();
            Err(ErrorCode::Internal)
        }
    }
}
