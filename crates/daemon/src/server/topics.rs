//! Daemon handlers for partitioned topics, consumer groups, fenced acks, replay,
//! and waking idle subscribers (F3 / #551).

use super::{Shared, err, lock};
use crate::controllers::partitions::PartitionController;
use crate::holder_client::nudge_holder_if_safe;
use crate::store::partitions::PartitionError;
use crate::transport::session_dir;
use poimen_domain::topology::{PaneId, WorkspaceId};
use poimen_protocol::coordination::{Coordination, TopicAction};
use poimen_protocol::{ErrorCode, ResponseBody};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;
const WAKE_TIMEOUT: Duration = Duration::from_millis(250);
const NON_MCP_EXCERPT_CHARS: usize = 160;

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_opt_uuid(raw: Option<&str>, field: &str) -> Result<Option<Uuid>, (ErrorCode, String)> {
    match raw.filter(|s| !s.trim().is_empty()) {
        Some(s) => Uuid::parse_str(s.trim())
            .map(Some)
            .map_err(|_| (ErrorCode::InvalidRequest, format!("invalid {field}: {s:?}"))),
        None => Ok(None),
    }
}

fn map_err(e: PartitionError) -> (ErrorCode, String) {
    let code = match &e {
        PartitionError::InvalidInput(_)
        | PartitionError::NotFound(_)
        | PartitionError::OffsetBeyondHead { .. } => ErrorCode::InvalidRequest,
        PartitionError::NotOwner { .. } | PartitionError::WrongConsumer { .. } => {
            ErrorCode::PermissionDenied
        }
        PartitionError::Conflict(_) => ErrorCode::IdempotencyConflict,
        PartitionError::StaleLease { .. } | PartitionError::LimitReached { .. } => {
            ErrorCode::InvalidState
        }
        PartitionError::Storage(_) => ErrorCode::Internal,
    };
    (code, e.to_string())
}

fn clamp_limit(limit: Option<u32>) -> usize {
    limit
        .map(|n| (n as usize).clamp(1, MAX_LIMIT))
        .unwrap_or(DEFAULT_LIMIT)
}

fn sanitize_single_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        let safe =
            if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                ch
            };
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        out.push(safe);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn provider_speaks_mcp(provider: Option<&str>) -> bool {
    matches!(provider, Some("claude" | "codex"))
}

/// Notify subscribed idle terminal agents holding a lease on `(topic, partition)`.
/// MCP-capable agents receive a short poll prompt; non-MCP agents receive the sanitized
/// event excerpt directly in their terminal. Blocked approval prompts are never touched.
#[allow(clippy::too_many_arguments)]
fn wake_subscribers(
    shared: &Shared,
    workspace: WorkspaceId,
    topic: &str,
    run_uid: Option<Uuid>,
    partition: u32,
    offset: u64,
    sender: &str,
    payload: &str,
) -> Vec<String> {
    if run_uid.is_some() {
        let _ = shared.flow_wake.try_send(());
    }
    let ws_str = workspace.to_string();
    let targets = {
        let store = lock(&shared.store);
        if let Some(id) = run_uid
            && store
                .get_event_run(id)
                .map_or(true, |r| r.is_some_and(|r| r.state.suppresses_wake()))
        {
            return Vec::new();
        }
        let Ok(consumers) = PartitionController::subscribers_for_partition(
            &store, topic, &ws_str, run_uid, partition, sender,
        ) else {
            return Vec::new();
        };
        if consumers.is_empty() {
            return Vec::new();
        }
        let Ok(agents) = store.list_agents(Some(workspace)) else {
            return Vec::new();
        };
        drop(store);
        let reg = lock(&shared.registry);
        consumers
            .into_iter()
            .filter_map(|consumer| {
                let agent = agents.iter().find(|a| a.name == consumer)?;
                let live = reg
                    .sessions
                    .get(&agent.session)
                    .is_some_and(|e| !e.session.state().is_final());
                if !live {
                    return None;
                }
                let mcp = provider_speaks_mcp(agent.provider.as_deref());
                Some((consumer, agent.session, mcp))
            })
            .collect::<Vec<_>>()
    };

    let mut woken = Vec::with_capacity(targets.len());
    let mut jobs = Vec::with_capacity(targets.len());
    let excerpt = sanitize_single_line(payload, NON_MCP_EXCERPT_CHARS);
    for (consumer, session, mcp) in targets {
        let notice = if mcp {
            format!(
                "[poimen] new message on topic '{topic}' (p:{partition} offset:{offset} from {sender}): call poimen_topic_poll for '{topic}'."
            )
        } else {
            format!(
                "[poimen] topic '{topic}' (p:{partition} offset:{offset} from {sender}): {excerpt}"
            )
        };
        let dir = session_dir(&shared.cfg.runtime_dir, session);
        woken.push(consumer);
        jobs.push((dir, session, notice));
    }
    // Decouple terminal/holder wakeup IPC from `publish` latency so slow or busy holders
    // never block the topic bus writer.
    if !jobs.is_empty() {
        let _ = std::thread::Builder::new()
            .name("poimen-topic-wake".into())
            .spawn(move || {
                for (dir, session, notice) in jobs {
                    let _ = nudge_holder_if_safe(&dir, session, &notice, WAKE_TIMEOUT);
                }
            });
    }
    woken
}

/// Handle operator/CLI `RequestBody::Topic`.
pub(super) fn handle_operator(
    shared: &Shared,
    scope: Option<WorkspaceId>,
    action: TopicAction,
) -> ResponseBody {
    match execute_operator(shared, scope, action) {
        Ok(data) => ResponseBody::Topic { data },
        Err((code, msg)) => err(code, msg),
    }
}

fn execute_operator(
    shared: &Shared,
    scope: Option<WorkspaceId>,
    action: TopicAction,
) -> Result<Value, (ErrorCode, String)> {
    if let (Some(bound), Some(target)) = (scope, action.workspace())
        && bound != target
    {
        return Err((
            ErrorCode::PermissionDenied,
            "topic request outside the calling workspace".into(),
        ));
    }
    match action {
        TopicAction::List { workspace, run_uid } => {
            let ws = scope.or(workspace).map(|w| w.to_string());
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let topics = PartitionController::list_topics(&lock(&shared.store), ws.as_deref(), run)
                .map_err(map_err)?;
            Ok(json!({ "ok": true, "topics": topics }))
        }
        TopicAction::Create {
            workspace,
            topic,
            partitions,
            max_messages,
            run_uid,
            owner,
            owner_only,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let owner = owner.unwrap_or_else(|| "operator".into());
            let rec = PartitionController::create_scoped_topic(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
                &owner,
                partitions,
                max_messages,
                owner_only,
                now_ms(),
            )
            .map_err(map_err)?;
            Ok(json!({ "ok": true, "topic": rec }))
        }
        TopicAction::Publish {
            workspace,
            topic,
            run_uid,
            sender,
            key,
            payload,
            message_uid,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let uid =
                parse_opt_uuid(message_uid.as_deref(), "message_uid")?.unwrap_or_else(Uuid::now_v7);
            let sender = sender.unwrap_or_else(|| "operator".into());
            let outcome = PartitionController::publish_scoped(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
                &sender,
                uid,
                key.as_deref(),
                &payload,
                now_ms(),
            )
            .map_err(map_err)?;
            let woken = if outcome.deduplicated {
                Vec::new()
            } else {
                wake_subscribers(
                    shared,
                    workspace,
                    &topic,
                    run,
                    outcome.message.partition,
                    outcome.message.offset,
                    &sender,
                    &payload,
                )
            };
            Ok(json!({
                "ok": true,
                "message": outcome.message,
                "deduplicated": outcome.deduplicated,
                "woken": woken,
            }))
        }
        TopicAction::Subscribe {
            workspace,
            topic,
            run_uid,
            consumer,
            group,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let sub = PartitionController::subscribe(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
                &consumer,
                group.as_deref(),
                now_ms(),
            )
            .map_err(map_err)?;
            Ok(json!({ "ok": true, "subscription": sub }))
        }
        TopicAction::Tail {
            workspace,
            topic,
            run_uid,
            partition,
            limit,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let msgs = PartitionController::tail(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
                partition,
                clamp_limit(limit),
            )
            .map_err(map_err)?;
            Ok(json!({ "ok": true, "topic": topic, "messages": msgs }))
        }
        TopicAction::Replay {
            workspace,
            topic,
            run_uid,
            partition,
            from_offset,
            limit,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let msgs = PartitionController::replay_scoped(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
                partition,
                from_offset,
                clamp_limit(limit),
            )
            .map_err(map_err)?;
            Ok(json!({ "ok": true, "topic": topic, "messages": msgs }))
        }
        TopicAction::Groups {
            workspace,
            topic,
            run_uid,
        } => {
            let run = parse_opt_uuid(run_uid.as_deref(), "run_uid")?;
            let groups = PartitionController::groups(
                &lock(&shared.store),
                &topic,
                &workspace.to_string(),
                run,
            )
            .map_err(map_err)?;
            Ok(json!({ "ok": true, "topic": topic, "groups": groups }))
        }
    }
}

/// Resolve the effective `run_uid` for an authenticated agent. If the agent belongs to a
/// managed pattern run, its topic calls are pinned to that run and cannot cross into another.
fn resolve_agent_run(
    shared: &Shared,
    pane: PaneId,
    attempt: Uuid,
    requested: Option<&str>,
) -> Result<Option<Uuid>, (ErrorCode, String)> {
    let parsed = parse_opt_uuid(requested, "run_uid")?;
    let db = lock(&shared.store);
    let internal = |e: std::io::Error| (ErrorCode::Internal, e.to_string());
    let bound = db
        .find_event_agent_by_pane(&pane.to_string(), attempt)
        .map_err(internal)?
        .map(|a| a.run_uid)
        .or_else(|| db.pattern_actor(pane, attempt).ok().map(|(run, _)| run));
    if bound.is_none()
        && let Some(id) = parsed
        && db.get_event_run(id).map_err(internal)?.is_some()
    {
        return Err((
            ErrorCode::PermissionDenied,
            "not a member of this run".into(),
        ));
    }
    match (bound, parsed) {
        (Some(own), Some(other)) if own != other => Err((
            ErrorCode::PermissionDenied,
            "cannot access topics of another run".into(),
        )),
        (Some(own), _) => Ok(Some(own)),
        (None, req) => Ok(req),
    }
}

/// Handle authenticated MCP / `agent coord` topic operations (#551).
pub(super) fn handle_agent(
    shared: &Shared,
    pane: PaneId,
    attempt: Uuid,
    agent_name: &str,
    action: Coordination,
) -> Result<Value, (ErrorCode, String)> {
    let ws = pane.workspace();
    let ws_str = ws.to_string();
    if let Some(agent) = lock(&shared.store)
        .find_event_agent_by_pane(&pane.to_string(), attempt)
        .map_err(|e| (ErrorCode::Internal, e.to_string()))?
    {
        use Coordination::*;
        let allowed = match &action {
            TopicCreate { .. } => false,
            TopicPublish { topic, .. } => agent.publishes.contains(topic),
            TopicPoll { topic, group, .. }
            | TopicSubscribe { topic, group, .. }
            | TopicAck { topic, group, .. } => {
                agent.consumes.contains(topic)
                    && group.as_ref().is_none_or(|g| g == &agent.consumer_group)
            }
            TopicReplay { topic, .. } => {
                agent.consumes.contains(topic) || agent.publishes.contains(topic)
            }
            _ => true,
        };
        if !allowed {
            return Err((
                ErrorCode::PermissionDenied,
                "outside declared topics or group".into(),
            ));
        }
    }
    match action {
        Coordination::TopicList { run_uid } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let topics = PartitionController::list_topics(&lock(&shared.store), Some(&ws_str), run)
                .map_err(map_err)?;
            let topics: Vec<_> = topics.into_iter().filter(|t| t.run_uid == run).collect();
            Ok(json!({ "topics": topics }))
        }
        Coordination::TopicCreate {
            topic,
            partitions,
            max_messages,
            run_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let rec = PartitionController::create_scoped_topic(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                agent_name,
                partitions,
                max_messages,
                false,
                now_ms(),
            )
            .map_err(map_err)?;
            Ok(json!({ "topic": rec }))
        }
        Coordination::TopicPublish {
            topic,
            payload,
            key,
            run_uid,
            message_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let uid =
                parse_opt_uuid(message_uid.as_deref(), "message_uid")?.unwrap_or_else(Uuid::now_v7);
            let outcome = PartitionController::publish_scoped(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                agent_name,
                uid,
                key.as_deref(),
                &payload,
                now_ms(),
            )
            .map_err(map_err)?;
            let woken = if outcome.deduplicated {
                Vec::new()
            } else {
                wake_subscribers(
                    shared,
                    ws,
                    &topic,
                    run,
                    outcome.message.partition,
                    outcome.message.offset,
                    agent_name,
                    &payload,
                )
            };
            Ok(json!({
                "message": outcome.message,
                "deduplicated": outcome.deduplicated,
                "woken": woken,
            }))
        }
        Coordination::TopicSubscribe {
            topic,
            group,
            run_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let sub = PartitionController::subscribe(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                agent_name,
                group.as_deref(),
                now_ms(),
            )
            .map_err(map_err)?;
            Ok(json!({ "subscription": sub }))
        }
        Coordination::TopicPoll {
            topic,
            group,
            partition,
            lease_generation,
            limit,
            run_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let messages = PartitionController::poll_consumer(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                agent_name,
                group.as_deref(),
                partition,
                lease_generation,
                clamp_limit(limit),
            )
            .map_err(map_err)?;
            Ok(json!({ "topic": topic, "messages": messages }))
        }
        Coordination::TopicAck {
            topic,
            partition,
            offset,
            group,
            lease_generation,
            run_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let lease = PartitionController::ack_consumer(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                agent_name,
                group.as_deref(),
                partition,
                offset,
                lease_generation,
                now_ms(),
            )
            .map_err(map_err)?;
            Ok(json!({ "lease": lease }))
        }
        Coordination::TopicReplay {
            topic,
            partition,
            from_offset,
            limit,
            run_uid,
        } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let messages = PartitionController::replay_scoped(
                &lock(&shared.store),
                &topic,
                &ws_str,
                run,
                partition,
                from_offset,
                clamp_limit(limit),
            )
            .map_err(map_err)?;
            Ok(json!({ "topic": topic, "messages": messages }))
        }
        Coordination::TopicGroups { topic, run_uid } => {
            let run = resolve_agent_run(shared, pane, attempt, run_uid.as_deref())?;
            let groups = PartitionController::groups(&lock(&shared.store), &topic, &ws_str, run)
                .map_err(map_err)?;
            Ok(json!({ "topic": topic, "groups": groups }))
        }
        _ => Err((ErrorCode::InvalidRequest, "not a topic action".into())),
    }
}
