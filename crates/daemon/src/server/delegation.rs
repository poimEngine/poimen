//! Authenticated daemon-to-daemon remote delegation host and client (`poimen/delegation/v1`).
//!
//! Destination B serves [`DelegationRequest`] streams arriving via the daemon's private `Door`
//! (`DoorKind::Delegation`) with the peer ID already authenticated by `poimen-net` (Ed25519).
//! Every remote launch validates B's own `peer_quotas` (`poimen mesh quota`) and local capacity,
//! intersects role ceilings without escalating privileges, isolates each attempt in a private
//! directory (`0700`), and publishes verifiable SHA-256 `Result` evidence on completion.
use super::*;
use crate::holder_client::connect_and_hello;
use crate::store::assignments::{RemoteAttempt, RemoteAttemptPhase, RemoteReservation};
use crate::store::results::{AckRemoteResult, PublishRemoteResult};
use poimen_domain::topology::MachineId;
use poimen_protocol::delegation::{DelegationReply, DelegationRequest, MAX_RESULT_PAYLOAD_BYTES};
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody,
};
use poimen_protocol::netd::{ClientHello, DoorKind};
use poimen_protocol::{read_frame, write_frame};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const RPC_TIMEOUT: Duration = Duration::from_secs(20);

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn refused(code: impl Into<String>, message: impl Into<String>) -> DelegationReply {
    DelegationReply::Refused {
        code: code.into(),
        message: message.into(),
    }
}

/// Origin A: call destination peer `target_peer` over `poimen/delegation/v1` using a one-use
/// helper ticket from `shared.netd`.
pub(super) fn call_peer(
    shared: &Shared,
    target_peer: &str,
    request: &DelegationRequest,
) -> Result<DelegationReply, String> {
    let netd = shared
        .netd
        .get()
        .ok_or_else(|| "network link is off".to_string())?;
    let (door_path, ticket) = netd
        .ticket(target_peer)
        .ok_or_else(|| "network helper is not ready to issue a delegation ticket".to_string())?;
    let mut stream = UnixStream::connect(&door_path)
        .map_err(|e| format!("cannot connect to client door: {e}"))?;
    let _ = stream.set_read_timeout(Some(RPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));
    write_frame(
        &mut stream,
        &ClientHello {
            ticket,
            kind: DoorKind::Delegation,
        },
    )
    .map_err(|e| format!("delegation hello failed: {e:?}"))?;
    write_frame(&mut stream, request)
        .map_err(|e| format!("delegation request write failed: {e:?}"))?;
    read_frame::<_, DelegationReply>(&mut stream)
        .map_err(|e| format!("delegation reply failed: {e:?}"))
}

/// Destination B: serve one authenticated `DoorKind::Delegation` RPC stream from `peer`.
pub(super) fn serve(shared: &Arc<Shared>, peer: &str, mut conn: UnixStream) {
    let _ = conn.set_read_timeout(Some(RPC_TIMEOUT));
    let _ = conn.set_write_timeout(Some(RPC_TIMEOUT));
    let req = match read_frame::<_, DelegationRequest>(&mut conn) {
        Ok(r) => r,
        Err(_) => {
            let _ = write_frame(&mut conn, &refused("malformed", "invalid delegation frame"));
            return;
        }
    };
    if let Err(code) = req.check() {
        let _ = write_frame(
            &mut conn,
            &refused(code, "delegation request failed bounds check"),
        );
        return;
    }
    let reply = match req {
        DelegationRequest::Launch {
            assignment_uid,
            attempt_uid,
            fence,
            request_id,
            workspace,
            name,
            role,
            task,
            memory_mib,
            permission_ceiling,
            read_only,
        } => handle_launch(
            shared,
            &conn,
            peer,
            LaunchArgs {
                assignment_uid,
                attempt_uid,
                fence,
                request_id,
                workspace,
                name,
                role,
                task,
                memory_mib,
                permission_ceiling,
                read_only,
            },
        ),
        DelegationRequest::Status {
            assignment_uid,
            attempt_uid,
            fence,
        } => handle_status(shared, peer, assignment_uid, attempt_uid, fence),
        DelegationRequest::Cancel {
            assignment_uid,
            attempt_uid,
            fence,
            reason,
        } => handle_cancel(shared, peer, assignment_uid, attempt_uid, fence, &reason),
        DelegationRequest::AckResult {
            result_uid,
            attempt_uid,
            fence,
            sha256,
            request_id,
        } => handle_ack_result(
            shared,
            peer,
            result_uid,
            attempt_uid,
            fence,
            sha256,
            request_id,
        ),
    };
    let _ = write_frame(&mut conn, &reply);
}

struct LaunchArgs {
    assignment_uid: Uuid,
    attempt_uid: Uuid,
    fence: u64,
    request_id: Uuid,
    workspace: String,
    name: String,
    role: String,
    task: String,
    memory_mib: u64,
    permission_ceiling: String,
    read_only: bool,
}

fn local_machine_id(shared: &Shared) -> MachineId {
    shared
        .netd
        .get()
        .and_then(|n| n.id())
        .and_then(|id| MachineId::parse(&id).ok())
        .unwrap_or_else(MachineId::local)
}

fn handle_launch(
    shared: &Arc<Shared>,
    conn: &UnixStream,
    peer: &str,
    args: LaunchArgs,
) -> DelegationReply {
    use poimen_config::{PermissionCeiling, config_root, validate_slug};
    if validate_slug(&args.name).is_err() || validate_payload(&args.task).is_err() {
        return refused("invalid_request", "invalid agent name or task payload");
    }
    let Some(req_ceiling) = PermissionCeiling::parse_str(&args.permission_ceiling) else {
        return refused("invalid_request", "invalid permission_ceiling");
    };

    // Idempotent replay: if this exact (assignment_uid, attempt_uid, fence) already launched a
    // holder on B, return the existing session without launching a duplicate.
    if let Ok(Some(existing)) =
        lock(&shared.store).remote_attempt_for_assignment(peer, args.assignment_uid)
        && existing.attempt_uid == args.attempt_uid
        && existing.fence == args.fence
        && let Some(holder_uid) = existing.holder_uid
    {
        return DelegationReply::Launched {
            assignment_uid: args.assignment_uid,
            attempt_uid: args.attempt_uid,
            fence: args.fence,
            session_id: holder_uid,
            pane_id: None,
            workspace: args.workspace,
        };
    }

    // Step 1: Enforce destination B's offered peer quota (`poimen mesh quota`).
    let quota = match lock(&shared.store).peer_quota(peer) {
        Ok(Some(q)) => q,
        Ok(None) => {
            return refused(
                "zero_quota",
                "target machine offers zero quota to this peer; run `poimen mesh quota <PEER> <MIB> <SESSIONS>` on the target machine",
            );
        }
        Err(e) => return refused("internal", format!("quota lookup failed: {e}")),
    };

    // Refresh any tracked remote attempts for `peer` so finished sessions release quota slots.
    let prior_attempts = lock(&shared.store)
        .remote_attempts_for_origin(peer)
        .unwrap_or_default();
    let mut active_sessions = 0u32;
    let mut used_bytes = 0u64;
    for att in prior_attempts {
        if !matches!(
            att.phase,
            RemoteAttemptPhase::Claiming
                | RemoteAttemptPhase::Committed
                | RemoteAttemptPhase::SpawnIntended
                | RemoteAttemptPhase::Running
        ) {
            continue;
        }
        let still_live = if let Some(sid_str) = &att.holder_uid
            && let Ok(sid) = sid_str.parse::<SessionId>()
        {
            refresh_entry(&shared.registry, sid);
            lock(&shared.registry)
                .sessions
                .get(&sid)
                .is_some_and(|e| !e.session.state().is_final())
        } else {
            true
        };
        if still_live {
            active_sessions = active_sessions.saturating_add(1);
            if let Ok(Some(res)) = lock(&shared.store).remote_reservation(att.attempt_uid) {
                used_bytes = used_bytes.saturating_add(res.bytes);
            }
        } else {
            let store = lock(&shared.store);
            let _ = store.set_remote_reservation_phase(att.attempt_uid, "released");
            let _ = store.set_remote_attempt_phase(att.attempt_uid, RemoteAttemptPhase::Finished);
        }
    }

    if active_sessions >= quota.max_sessions {
        return refused(
            "quota_sessions",
            format!(
                "peer active remote sessions ({active_sessions}) reached quota max_sessions ({})",
                quota.max_sessions
            ),
        );
    }
    let requested_bytes = args.memory_mib.saturating_mul(1024 * 1024);
    let quota_bytes = quota.memory_mib.saturating_mul(1024 * 1024);
    if used_bytes.saturating_add(requested_bytes) > quota_bytes {
        return refused(
            "quota_memory",
            format!(
                "requested {} MiB exceeds remaining peer memory quota (used {} / {} MiB)",
                args.memory_mib,
                used_bytes / (1024 * 1024),
                quota.memory_mib
            ),
        );
    }

    // Step 2: Load B's own configuration, intersect role ceilings, and prepare private attempt dir.
    let root = match config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    ) {
        Ok(r) => r,
        Err(_) => return refused("invalid_state", "cannot resolve config root on target"),
    };
    let cfg = match poimen_config::load(&root, None, shared.cfg.owner_uid) {
        Ok(loaded) => loaded.config,
        Err(e) => return refused("invalid_state", format!("cannot load target config: {e}")),
    };
    let Some(mut role) = cfg.roles.get(&args.role).cloned() else {
        return refused(
            "invalid_request",
            format!("unknown role {:?} on target machine", args.role),
        );
    };
    role.permission_ceiling = role.permission_ceiling.min(req_ceiling);
    role.read_only_default |= args.read_only;
    role.can_spawn = false;

    // Pick role's preferred available instruction-capable vendor on B, or fallback to any
    // available instruction-capable vendor (e.g. claude or simulator).
    let can_use = |name: &str, v: &poimen_config::VendorSpec| {
        v.available()
            && crate::adapters::Plan::check(&cfg, &role, name, false)
                .is_ok_and(|p| p.injects_instructions())
    };
    let provider = if cfg
        .vendors
        .get(&role.vendor)
        .is_some_and(|v| can_use(&role.vendor, v))
    {
        role.vendor.clone()
    } else if let Some((name, _)) = cfg.vendors.iter().find(|(n, v)| can_use(n, v)) {
        name.clone()
    } else {
        return refused(
            "unavailable_provider",
            format!(
                "no available instruction-capable vendor on target machine for role {}",
                role.name
            ),
        );
    };
    let vendor = match cfg.vendors.get(&provider) {
        Some(v) => v,
        None => return refused("unavailable_provider", "selected vendor missing"),
    };
    let plan = match crate::adapters::Plan::check(&cfg, &role, &provider, false) {
        Ok(p) if p.injects_instructions() => p,
        Ok(_) => {
            return refused(
                "invalid_request",
                "selected vendor cannot inject instructions",
            );
        }
        Err(e) => return refused("invalid_request", format!("adapter plan rejected: {e}")),
    };
    let model = role
        .model
        .clone()
        .filter(|_| role.vendor == provider)
        .or_else(|| vendor.default_model.clone());
    let mut launch_args = vendor.args.clone();
    if let (Some(flag), Some(model)) = (&vendor.model_flag, &model) {
        launch_args.extend([flag.clone(), model.clone()]);
    }

    let attempt_dir = shared
        .cfg
        .runtime_dir
        .join("delegated")
        .join(args.attempt_uid.to_string());
    if let Err(e) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&attempt_dir)
    {
        return refused("internal", format!("cannot create attempt dir: {e}"));
    }

    let prepared = match plan.prepare(
        &shared.cfg.runtime_dir,
        Some(&root),
        Some(&attempt_dir),
        None,
        &args.name,
        model.as_deref(),
        vendor.command.clone(),
        launch_args,
        Some(&args.task),
    ) {
        Ok(p) => p,
        Err(e) => return refused("invalid_state", format!("prepare failed: {e}")),
    };

    // Step 3: Persist local reservation + `spawn_intended` BEFORE launching holder (A15/A16).
    let now_ms = now_epoch_ms();
    {
        let store = lock(&shared.store);
        let res = RemoteReservation {
            attempt_uid: args.attempt_uid,
            assignment_uid: args.assignment_uid,
            origin: peer.to_owned(),
            bytes: requested_bytes,
            cpu_millis: 1000,
            expires_at_ms: now_ms.saturating_add(crate::DEFAULT_CLAIM_TTL_MS),
            phase: "held".into(),
        };
        if let Err(e) = store.hold_remote_reservation(&res) {
            return refused("internal", format!("cannot hold reservation: {e}"));
        }
        let attempt = RemoteAttempt {
            attempt_uid: args.attempt_uid,
            origin: peer.to_owned(),
            assignment_uid: args.assignment_uid,
            fence: args.fence,
            commit_request_id: args.request_id,
            holder_uid: None,
            phase: RemoteAttemptPhase::SpawnIntended,
        };
        if let Err(e) = store.record_remote_attempt(&attempt) {
            let _ = store.set_remote_reservation_phase(args.attempt_uid, "released");
            return refused("conflict", format!("cannot record remote attempt: {e}"));
        }
    }

    let scope = Scope {
        policy: prepared.policy,
        root: format!("remote:{peer}:{}", args.assignment_uid),
        depth: 1,
        cwd: attempt_dir.display().to_string(),
    };
    let req_id_str = args.request_id.to_string();
    match handle_create(
        shared,
        conn,
        &prepared.launch.program,
        &prepared.launch.args,
        Some(&scope.cwd),
        None,
        None,
        Some(&req_id_str),
        &prepared.env,
        Some(&scope),
        true,
    ) {
        ResponseBody::Created { info } => {
            let sid = info.id.to_string();
            let store = lock(&shared.store);
            let _ = store.bind_remote_attempt_holder(args.attempt_uid, &sid);
            let _ = store.set_remote_reservation_phase(args.attempt_uid, "consumed");
            let workspace = info
                .topology
                .as_ref()
                .map(|t| t.workspace.to_string())
                .unwrap_or_else(|| "w1".into());
            DelegationReply::Launched {
                assignment_uid: args.assignment_uid,
                attempt_uid: args.attempt_uid,
                fence: args.fence,
                session_id: sid,
                pane_id: info.topology.map(|t| t.pane.to_string()),
                workspace,
            }
        }
        ResponseBody::Error { code, message } => {
            let store = lock(&shared.store);
            let _ = store.set_remote_reservation_phase(args.attempt_uid, "released");
            let _ = store
                .set_remote_attempt_phase(args.attempt_uid, RemoteAttemptPhase::FailedBeforeStart);
            let _ = std::fs::remove_dir_all(&prepared.directory);
            let err_code = match code {
                ErrorCode::ResourceCapacity => "capacity_wait",
                ErrorCode::PermissionDenied => "forbidden",
                ErrorCode::IdempotencyConflict => "conflict",
                _ => "launch_failed",
            };
            refused(err_code, message)
        }
        _ => {
            let store = lock(&shared.store);
            let _ = store.set_remote_reservation_phase(args.attempt_uid, "released");
            let _ = store
                .set_remote_attempt_phase(args.attempt_uid, RemoteAttemptPhase::FailedBeforeStart);
            let _ = std::fs::remove_dir_all(&prepared.directory);
            refused("internal", "unexpected create response")
        }
    }
}

fn read_session_snapshot(dir: &Path, session: SessionId) -> Vec<u8> {
    let Ok((mut sub, _)) = connect_and_hello(dir, session) else {
        return Vec::new();
    };
    let _ = sub.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = sub.set_write_timeout(Some(Duration::from_secs(3)));
    if write_frame(
        &mut sub,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Subscribe { from: Some(0) },
        },
    )
    .is_err()
    {
        return Vec::new();
    }
    match read_frame::<_, HolderResponse>(&mut sub) {
        Ok(HolderResponse {
            body: HolderResponseBody::Snapshot { mut data, .. },
            ..
        }) => {
            if data.len() > MAX_RESULT_PAYLOAD_BYTES {
                let start = data.len() - MAX_RESULT_PAYLOAD_BYTES;
                data.drain(..start);
            }
            data
        }
        _ => Vec::new(),
    }
}

fn handle_status(
    shared: &Arc<Shared>,
    peer: &str,
    assignment_uid: Uuid,
    attempt_uid: Uuid,
    fence: u64,
) -> DelegationReply {
    let attempt = match lock(&shared.store).remote_attempt_for_assignment(peer, assignment_uid) {
        Ok(Some(a)) if a.attempt_uid == attempt_uid && a.fence == fence => a,
        Ok(Some(_)) => return refused("conflict", "attempt_uid or fence mismatch"),
        Ok(None) => return refused("not_found", "unknown remote assignment for peer"),
        Err(e) => return refused("internal", format!("attempt lookup failed: {e}")),
    };

    // If Result was already published on B, return the exact same result_uid + sha256 + payload.
    if let Ok(Some((result_uid, sha256, bytes))) =
        lock(&shared.store).remote_result_by_attempt(attempt_uid, fence)
    {
        return DelegationReply::Status {
            assignment_uid,
            attempt_uid,
            fence,
            state: "finished".into(),
            session_id: attempt.holder_uid,
            result_uid: Some(result_uid),
            result_sha256: Some(sha256),
            result_payload: Some(String::from_utf8_lossy(&bytes).into_owned()),
        };
    }

    let Some(sid_str) = attempt.holder_uid.clone() else {
        return DelegationReply::Status {
            assignment_uid,
            attempt_uid,
            fence,
            state: attempt.phase.as_str().into(),
            session_id: None,
            result_uid: None,
            result_sha256: None,
            result_payload: None,
        };
    };
    let Ok(sid) = sid_str.parse::<SessionId>() else {
        return refused("internal", "corrupt session id");
    };
    refresh_entry(&shared.registry, sid);
    let (is_final, dir, workspace) = {
        let reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get(&sid) else {
            return DelegationReply::Status {
                assignment_uid,
                attempt_uid,
                fence,
                state: "finished".into(),
                session_id: Some(sid_str),
                result_uid: None,
                result_sha256: None,
                result_payload: None,
            };
        };
        let ws = entry
            .topology
            .as_ref()
            .map(|t| t.workspace.to_string())
            .unwrap_or_else(|| "w1".into());
        (entry.session.state().is_final(), entry.dir.clone(), ws)
    };

    if !is_final {
        return DelegationReply::Status {
            assignment_uid,
            attempt_uid,
            fence,
            state: "running".into(),
            session_id: Some(sid_str),
            result_uid: None,
            result_sha256: None,
            result_payload: None,
        };
    }

    // Session finished on B: capture bounded output, publish Result + evidence atomically, and
    // release B's local reservation.
    let raw_bytes = read_session_snapshot(&dir, sid);
    let payload_text = String::from_utf8_lossy(&raw_bytes).into_owned();
    let payload_bytes = payload_text.as_bytes().to_vec();
    let result_uid = Uuid::now_v7();
    let authority_b = local_machine_id(shared);
    let published = lock(&shared.store).publish_remote_result(
        "delegation-host",
        Uuid::now_v7(),
        &authority_b,
        PublishRemoteResult {
            result_uid,
            workspace,
            name: format!("remote-{attempt_uid}"),
            attempt_uid,
            assignment_uid,
            origin: peer.to_owned(),
            fence,
            artifact_ref: format!("remote-output:{sid_str}"),
            payload: payload_bytes,
            now_ms: now_epoch_ms(),
        },
    );
    match published {
        Ok(rec) => {
            let store = lock(&shared.store);
            let _ = store.set_remote_reservation_phase(attempt_uid, "released");
            DelegationReply::Status {
                assignment_uid,
                attempt_uid,
                fence,
                state: "finished".into(),
                session_id: Some(sid_str),
                result_uid: Some(rec.result_uid),
                result_sha256: Some(rec.sha256),
                result_payload: Some(payload_text),
            }
        }
        Err(e) => refused(e.code(), format!("cannot publish result: {e:?}")),
    }
}

fn handle_cancel(
    shared: &Arc<Shared>,
    peer: &str,
    assignment_uid: Uuid,
    attempt_uid: Uuid,
    fence: u64,
    _reason: &str,
) -> DelegationReply {
    let attempt = match lock(&shared.store).remote_attempt_for_assignment(peer, assignment_uid) {
        Ok(Some(a)) if a.attempt_uid == attempt_uid && a.fence == fence => a,
        Ok(Some(_)) => return refused("conflict", "attempt_uid or fence mismatch"),
        Ok(None) => return refused("not_found", "unknown remote assignment for peer"),
        Err(e) => return refused("internal", format!("attempt lookup failed: {e}")),
    };
    let mut stopped = false;
    if let Some(sid_str) = &attempt.holder_uid
        && let Ok(sid) = sid_str.parse::<SessionId>()
    {
        refresh_entry(&shared.registry, sid);
        let is_live = lock(&shared.registry)
            .sessions
            .get(&sid)
            .is_some_and(|e| !e.session.state().is_final());
        if is_live {
            let _ = handle_stop(shared, sid);
            stopped = true;
        }
    }
    let store = lock(&shared.store);
    let _ = store.set_remote_reservation_phase(attempt_uid, "released");
    let _ = store.set_remote_attempt_phase(attempt_uid, RemoteAttemptPhase::Finished);
    DelegationReply::Cancelled {
        assignment_uid,
        attempt_uid,
        fence,
        stopped,
    }
}

fn handle_ack_result(
    shared: &Arc<Shared>,
    peer: &str,
    result_uid: Uuid,
    attempt_uid: Uuid,
    fence: u64,
    sha256: String,
    request_id: Uuid,
) -> DelegationReply {
    let authority_b = local_machine_id(shared);
    let expected_version = lock(&shared.store)
        .resource(result_uid)
        .map(|r| r.resource_version)
        .unwrap_or(1);
    match lock(&shared.store).acknowledge_remote_result(
        peer,
        request_id,
        &authority_b,
        AckRemoteResult {
            result_uid,
            requester_peer: peer.to_owned(),
            expected_version,
            attempt_uid,
            fence,
            sha256,
            now_ms: now_epoch_ms(),
        },
    ) {
        Ok(ack) => DelegationReply::ResultAcked {
            result_uid: ack.result_uid,
            attempt_uid: ack.attempt_uid,
            fence: ack.fence,
            sha256: ack.sha256,
            resource_version: ack.resource_version,
        },
        Err(e) => refused(e.code(), format!("ack_result rejected: {e:?}")),
    }
}
