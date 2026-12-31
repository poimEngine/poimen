//! Flow v2 operator controls and authenticated agent context. The store is the
//! authority for membership. No holder IPC while holding the writer lock.
pub(in crate::server) mod bindings;
pub(in crate::server) mod launch;
mod native;
pub(in crate::server) mod relations;
mod remote;
mod scheduler;
use super::{Shared, Store, err, handle_stop, lock, probe_with_timeout, session_dir};
use crate::store::event_runs::{EventAgentRecord, EventRunRecord, EventRunState as State};
use poimen_domain::{flow::Flow, session::SessionId, topology::PaneId};
use poimen_protocol::{
    ErrorCode, ResponseBody,
    coordination::{Coordination, EventRunAction as Action},
};
pub(super) use remote::start as start_remote_scheduler;
pub(super) use scheduler::start_scheduler;
use serde_json::{Value, json};
use std::{io, os::unix::net::UnixStream, time::Duration};
use uuid::Uuid;

type Failure = (ErrorCode, String);
type Outcome<T> = Result<T, Failure>;
fn invalid(e: impl ToString) -> Failure {
    (ErrorCode::InvalidRequest, e.to_string())
}
fn internal(e: impl ToString) -> Failure {
    (ErrorCode::Internal, e.to_string())
}
fn denied() -> Failure {
    (
        ErrorCode::PermissionDenied,
        "outside this event pattern run".into(),
    )
}
fn now() -> i64 {
    super::topics::now_ms()
}

pub(super) fn handle(shared: &Shared, conn: &UnixStream, action: Action) -> ResponseBody {
    match execute(shared, conn, action) {
        Ok(data) => ResponseBody::EventRun { data },
        Err((code, message)) => err(code, message),
    }
}

fn execute(shared: &Shared, conn: &UnixStream, action: Action) -> Outcome<Value> {
    use Action::*;
    let ws = action.workspace().map(|w| w.to_string());
    let id = match &action {
        List { .. } => {
            let runs = lock(&shared.store)
                .list_event_runs(ws.as_deref())
                .map_err(internal)?;
            let rows: Vec<_>=runs.iter().map(|r|json!({"run_uid":r.run_uid,"workspace":r.workspace,
                "pattern_name":r.pattern_name,"state":r.state,"reason":r.reason.as_deref().map(|s|s.chars().take(120).collect::<String>()),
                "task_uid":r.task_uid,"created_at_ms":r.created_at_ms})).collect();
            return Ok(json!({"ok":true,"runs":rows}));
        }
        Start { .. } => return launch::start(shared, Some(conn), action, None),
        Graph { run_uid, .. }
        | Evidence { run_uid, .. }
        | Observe { run_uid, .. }
        | Status { run_uid, .. }
        | Pause { run_uid, .. }
        | Resume { run_uid, .. }
        | Stop { run_uid, .. } => Uuid::parse_str(run_uid).map_err(invalid)?,
    };
    let agents = {
        let db = lock(&shared.store);
        let run = db
            .get_event_run(id)
            .map_err(internal)?
            .filter(|r| Some(&r.workspace) == ws.as_ref())
            .ok_or_else(denied)?;
        let next = match action {
            Graph { offset, .. } => {
                let start = offset as usize;
                let text = run
                    .flow_json
                    .get(start..)
                    .ok_or_else(|| invalid("Invalid graph offset"))?;
                let mut end = text.len().min(4096);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                return Ok(json!({"text":&text[..end],"more":end<text.len()}));
            }
            Evidence { ref agent_name, .. } => {
                return db.canvas_evidence(id, agent_name).map_err(internal);
            }
            Observe { after, .. } => {
                let (cursor, agents) = db
                    .canvas_members(id, i64::try_from(after).map_err(invalid)?)
                    .map_err(internal)?;
                return Ok(
                    json!({"run_uid":id,"pattern":run.pattern_name,"state":run.state,
                    "reason":run.reason,"cursor":cursor,"more":agents.len()==12,"agents":agents}),
                );
            }
            Status { .. } => return status(&db, &run),
            Pause { .. }
                if matches!(run.state, State::Running | State::Stalled | State::Degraded) =>
            {
                State::Paused
            }
            Resume { .. } if matches!(run.state, State::Paused | State::Stalled) => State::Running,
            Stop { .. } if run.state != State::Starting => {
                if run.state.is_terminal() {
                    run.state
                } else {
                    State::Stopped
                }
            }
            _ => {
                return Err((
                    ErrorCode::InvalidState,
                    format!("cannot change a {} run", run.state.as_str()),
                ));
            }
        };
        if !run.state.is_terminal() {
            db.event_transaction(|| {
                if next == State::Running {
                    db.clear_event_run_blocks(id, now())?;
                }
                db.set_event_run_state(id, next, None, now())
            })
            .map_err(internal)?;
        }
        db.list_event_run_agents(id).map_err(internal)?
    };
    if matches!(action, Stop { .. }) {
        stop_agents(shared, &agents)?;
    }
    if matches!(action, Resume { .. }) {
        let _ = shared.flow_wake.try_send(());
        resume_pending(shared, &agents);
    }
    inspect(shared, id)
}

fn inspect(shared: &Shared, id: Uuid) -> Outcome<Value> {
    let db = lock(&shared.store);
    status(
        &db,
        &db.get_event_run(id).map_err(internal)?.ok_or_else(denied)?,
    )
}
fn status(db: &Store, r: &EventRunRecord) -> Outcome<Value> {
    let agents = db.list_event_run_agents(r.run_uid).map_err(internal)?;
    let rows: Vec<_> = agents
        .iter()
        .map(|a| {
            json!({"agent_name":a.agent_name,"node_id":a.node_id,
        "replica_index":a.replica_index,"role":a.role,"pane":a.pane_id,"session":a.session_id,
        "start":a.is_starter,"consumer_group":a.consumer_group,"blocked_reason":a.blocked_reason})
        })
        .collect();
    let bindings: Option<Value> = db
        .event_bindings(r.run_uid)
        .map_err(internal)?
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(internal)?;
    let scheduled = db.schedule(r.run_uid).map_err(internal)?.is_some();
    let tickets = db.flow_tickets(r.run_uid).map_err(internal)?;
    let mut threads = std::collections::BTreeMap::new();
    let mut remote = std::collections::BTreeMap::new();
    for ticket in &tickets {
        if let Some(d) = db.flow_remote(ticket.attempt_uid).map_err(internal)? {
            remote.insert(ticket.attempt_uid,json!({"node":d.node.node,"machine":d.context.machine,"assignment":d.context.assignment,"attempt":d.context.attempt,"phase":if d.local {"local"}else{d.phase.as_str()},"policy":d.policy}));
        }
        if let Some(uid) = db.native_thread_for(ticket.attempt_uid).map_err(internal)? {
            threads.insert(ticket.node_id.clone(), uid);
        }
    }
    let topics = db
        .list_bus_topics(Some(&r.workspace), Some(r.run_uid))
        .map_err(internal)?;
    Ok(
        json!({"ok":true,"run_uid":r.run_uid,"workspace":r.workspace,"pattern":r.pattern_name,"goal":r.goal,
        "state":r.state,"reason":r.reason,"task_uid":r.task_uid,"bindings":bindings,"remote":remote,"agents":rows,"topics":topics,
        "origin":db.flow_origin_ids(r.run_uid).map_err(internal)?, "routes":db.flow_route_descriptors(r.run_uid).map_err(internal)?, "threads":threads,"schedule":if scheduled {"on_demand"} else {"eager"}, "tickets":tickets}),
    )
}

fn stop_agents(shared: &Shared, agents: &[EventAgentRecord]) -> Outcome<()> {
    let mut errors = Vec::new();
    for a in agents {
        let id = a
            .session_id
            .parse()
            .map_err(|_| internal("bad session id"))?;
        let live = lock(&shared.registry)
            .sessions
            .get(&id)
            .is_some_and(|e| !e.session.state().is_final());
        if live && let ResponseBody::Error { message, .. } = handle_stop(shared, id) {
            errors.push(message);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(internal(errors.join(", ")))
    }
}

pub(super) fn recover(shared: &Shared) -> io::Result<()> {
    lock(&shared.store).recover_flow_claims()?;
    let interrupted = lock(&shared.store).interrupted_event_runs()?;
    for id in interrupted {
        let agents = {
            let db = lock(&shared.store);
            db.set_event_run_state(id, State::Failed, Some("daemon interrupted startup"), now())?;
            db.list_event_run_agents(id)?
        };
        let _ = stop_agents(shared, &agents);
    }
    Ok(())
}

pub(super) fn agent(
    shared: &Shared,
    pane: PaneId,
    attempt: Uuid,
    action: Coordination,
) -> Outcome<Value> {
    let db = lock(&shared.store);
    let agent = db
        .find_event_agent_by_pane(&pane.to_string(), attempt)
        .map_err(internal)?
        .ok_or_else(denied)?;
    let id = agent.run_uid;
    let run = db.get_event_run(id).map_err(internal)?.ok_or_else(denied)?;
    let flow = Flow::from_json(run.flow_json.as_bytes()).map_err(internal)?;
    if matches!(action, Coordination::TaskContext {}) {
        let topology: Vec<_> = flow
            .nodes
            .iter()
            .map(|n| {
                json!({"id":n.id,"role":n.role,"start":n.start,
                    "replicas":n.effective_replicas(),"group":n.effective_consumer_group(),"consumes":n.consumes,"publishes":n.publishes})
            })
            .collect();
        let persona = agent.persona.as_deref().unwrap_or(&agent.role);
        let task = run
            .task_uid
            .and_then(|uid| db.task_by_uid(&run.workspace, uid).ok().flatten());
        return Ok(
            json!({"run_uid":id,"task_uid":run.task_uid,"task":task,"goal":run.goal,"pattern":run.pattern_name,
            "origin":db.flow_origin_ids(id).map_err(internal)?, "routes":db.flow_route_descriptors(id).map_err(internal)?.into_iter().filter(|r|r["source"]["node"]==agent.node_id || r["destination"]==agent.node_id).collect::<Vec<_>>(),
            "state":run.state,"persona":persona,"agent":agent,"coordinator":flow.coordinator,"topics":flow.topics,"nodes":topology}),
        );
    }
    if run.state.suppresses_wake() {
        return Err((ErrorCode::InvalidState, "run paused or finished".into()));
    }
    if flow.version == poimen_domain::flow::VERSION_V3
        && let Coordination::ReportDone { ref summary } = action
    {
        if summary.trim().is_empty() || summary.len() > 1024 {
            return Err(invalid("expected 1..1024 bytes"));
        }
        if agent.node_id == flow.coordinator
            && !db
                .flow_children_complete(id, &flow.coordinator)
                .map_err(internal)?
        {
            return Err((
                ErrorCode::InvalidState,
                "pending child completions or consultations".into(),
            ));
        }
        if !db
            .acknowledge_flow_node(attempt, summary, now())
            .map_err(internal)?
        {
            return Err((
                ErrorCode::InvalidState,
                "publish the required outputs before completing this node".into(),
            ));
        }
        if agent.node_id != flow.coordinator {
            let _ = shared.flow_wake.try_send(());
            return Ok(
                json!({"ok":true,"run_uid":id,"completed_node":agent.node_id,"attempt_uid":attempt}),
            );
        }
    }
    let (state, reason) = match action {
        Coordination::ReportBlocked { reason, details } if !reason.trim().is_empty() => (
            State::Stalled,
            match details {
                Some(d) => format!("{reason} — {d}"),
                None => reason,
            },
        ),
        Coordination::ReportDone { summary }
            if agent.node_id == flow.coordinator && run.state == State::Running =>
        {
            (State::Done, summary)
        }
        _ => return Err(denied()),
    };
    if reason.trim().is_empty() || reason.len() > 1024 {
        return Err(invalid("expected 1..1024 bytes"));
    }
    db.event_transaction(|| {
        if state == State::Stalled {
            db.set_event_agent_blocked(id, &agent.pane_id, Some(&reason), now())?;
        }
        db.set_event_run_state(id, state, Some(&reason), now())
    })
    .map_err(internal)?;
    Ok(json!({"ok":true,"run_uid":id,"state":state,"reason":reason}))
}

fn resume_pending(shared: &Shared, agents: &[EventAgentRecord]) {
    for a in agents {
        let Ok(session) = a.session_id.parse() else {
            continue;
        };
        let Ok(pane) = a.pane_id.parse::<PaneId>() else {
            continue;
        };
        for topic in &a.consumes {
            let pending = lock(&shared.store).poll_consumer_messages(
                topic,
                &pane.workspace().to_string(),
                Some(a.run_uid),
                &a.agent_name,
                Some(&a.consumer_group),
                None,
                None,
                1,
            );
            if let Ok(messages) = pending
                && !messages.is_empty()
            {
                let _ = crate::holder_client::nudge_holder_if_safe(
                    &session_dir(&shared.cfg.runtime_dir, session),
                    session,
                    &format!("[poimen] resumed, poll pending messages on {topic}"),
                    Duration::from_millis(250),
                );
                break;
            }
        }
    }
}

// Recheck under the writer lock after sampling holders. A publish, pause or
// explicit blockage during the probe takes precedence over an idle sample.
const QUIET_SECS: u64 = 60;
pub(super) fn reconcile(shared: &Shared) -> io::Result<()> {
    let runs = lock(&shared.store).active_event_runs()?;
    for run in runs {
        let id = run.run_uid;
        let db = lock(&shared.store);
        if db.schedule(id)?.is_some() {
            // Only explicit coordinator completion closes a demand-driven run. Dormant consumers
            // and admission waits are legitimate periods without a live holder.
            continue;
        }
        let agents = db.list_event_run_agents(id)?;
        drop(db);
        let ids: Vec<SessionId> = agents
            .iter()
            .filter_map(|a| a.session_id.parse().ok())
            .collect();
        let live: Vec<_> = {
            let reg = lock(&shared.registry);
            ids.iter()
                .copied()
                .filter(|id| {
                    reg.sessions
                        .get(id)
                        .is_some_and(|e| !e.session.state().is_final())
                })
                .collect()
        };
        let (next, reason) = if live.is_empty() {
            (State::Failed, Some("all agents exited"))
        } else if run.state == State::Stalled {
            continue;
        } else if live.len() != agents.len() {
            (State::Degraded, Some("agent exited before completion"))
        } else if now() - run.updated_at_ms >= QUIET_SECS as i64 * 1000
            && live.iter().all(|&session| {
                probe_with_timeout(
                    &session_dir(&shared.cfg.runtime_dir, session),
                    session,
                    Duration::from_millis(100),
                )
                .is_ok_and(|(_, s)| s.history.is_some_and(|h| h.idle_secs >= QUIET_SECS))
            })
        {
            let db = lock(&shared.store);
            let topics = db
                .list_bus_topics(Some(&run.workspace), Some(id))
                .map_err(io::Error::other)?;
            if topics.iter().all(|t| t.messages_count == 0) {
                (State::Stalled, Some("no publications"))
            } else if topics.iter().any(|t| {
                db.topic_groups_summary(&t.topic, &run.workspace, Some(id))
                    .map_or(true, |g| g.iter().any(|group| group.total_lag > 0))
            }) {
                (State::Stalled, Some("unacknowledged messages"))
            } else {
                (State::Done, Some("quiescent"))
            }
        } else {
            continue;
        };
        let db = lock(&shared.store);
        if run.state != next
            && db
                .get_event_run(id)?
                .is_some_and(|r| r.state == run.state && r.updated_at_ms == run.updated_at_ms)
        {
            db.set_event_run_state(id, next, reason, now())?;
        }
    }
    Ok(())
}
