//! Daemon-owned placement queue for new tasks. Each wake is a hint to rescan
//! durable due times. A single controller owns dispatch, including across restart.
mod dispatch;
mod placement;
pub(in crate::server) use placement::{prefer_local_flow, scoped_peer_available};
pub(super) mod report;
use super::*;
use crate::store::capacity::Job;
use poimen_protocol::capacity::*;
use poimen_protocol::delegation::{DelegationReply, DelegationRequest};
use poimen_protocol::write_frame;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn finish(job: &mut Job, state: TaskState, reason: &str) -> io::Result<()> {
    if state != job.task.state {
        if job.task.transitions.len() >= 12 {
            job.task.transitions.remove(0);
        }
        job.task.transitions.push(state);
    }
    job.task.state = state;
    job.task.reason = reason.into();
    Ok(())
}

fn new_job(workspace: WorkspaceId, request_id: Uuid, spec: TaskSpec) -> io::Result<Job> {
    if request_id.is_nil()
        || !spec.requirements.bounded()
        || spec.priority > 9
        || spec.memory_mib == 0
        || spec.memory_mib > crate::store::peers::MAX_PEER_QUOTA_MIB
        || !(1..=poimen_config::MAX_POLICY_DURATION_SECS).contains(&spec.duration_secs)
        || [
            &spec.name,
            &spec.policy,
            &spec.requirements.role,
            &spec.requirements.provider,
        ]
        .iter()
        .any(|s| poimen_config::validate_slug(s).is_err())
        || validate_payload(&spec.prompt).is_err()
        || spec.prompt.trim().is_empty()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid task, policy, provider, role, priority or demand",
        ));
    }
    Ok(Job {
        task: CapacityTask {
            workspace: workspace.to_string(),
            request_id,
            name: spec.name.clone(),
            created_ms: now(),
            priority: spec.priority,
            state: TaskState::Waiting,
            transitions: vec![TaskState::Waiting],
            reason: "pending evaluation".into(),
            decision: PlacementDecision {
                demand_bytes: spec.memory_mib << 20,
                selected: None,
                candidates: vec![],
                pressure: None,
            },
            launch: None,
            session: None,
            result_uid: None,
        },
        spec,
        revision: 0,
        failures: 0,
        cancel: false,
        after_stop: None,
        deadline_ms: None,
    })
}

fn command(
    shared: &Shared,
    workspace: WorkspaceId,
    action: TaskAction,
) -> io::Result<CapacityTask> {
    let job = match action {
        TaskAction::Preview { spec } => {
            let mut job = new_job(workspace, Uuid::now_v7(), spec)?;
            placement::decide(shared, &mut job)?;
            return Ok(job.task);
        }
        TaskAction::Submit { request_id, spec } => {
            let job = new_job(workspace, request_id, spec)?;
            lock(&shared.store).submit_capacity(&job)?
        }
        TaskAction::Show { request_id } | TaskAction::Cancel { request_id } => {
            let db = lock(&shared.store);
            let Some(mut job) = db.capacity_job(request_id, Some(&workspace.to_string()))? else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "unknown task in workspace",
                ));
            };
            if matches!(action, TaskAction::Show { .. })
                || matches!(
                    job.task.state,
                    TaskState::Cancelled | TaskState::Denied | TaskState::Finished
                )
            {
                return Ok(job.task);
            }
            job.cancel = true;
            if job.task.launch.is_some() {
                finish(
                    &mut job,
                    TaskState::CancelPending,
                    "waiting for confirmed stop",
                )?
            } else {
                finish(&mut job, TaskState::Cancelled, "cancelled by owner")?
            }
            db.save_capacity(&mut job, 0)?;
            job
        }
    };
    let _ = shared.capacity_wake.try_send(());
    Ok(job.task)
}

pub(super) fn handle(shared: &Shared, workspace: WorkspaceId, action: TaskAction) -> ResponseBody {
    match command(shared, workspace, action) {
        Ok(task) => ResponseBody::CapacityTask {
            task: Box::new(task),
        },
        Err(e) => err(
            match e.kind() {
                io::ErrorKind::InvalidInput | io::ErrorKind::NotFound => ErrorCode::InvalidRequest,
                io::ErrorKind::AlreadyExists => ErrorCode::IdempotencyConflict,
                io::ErrorKind::WouldBlock => ErrorCode::ResourceCapacity,
                _ => ErrorCode::Internal,
            },
            e.to_string(),
        ),
    }
}

fn step(shared: &Arc<Shared>, id: Uuid) -> io::Result<()> {
    let Some(mut job) = lock(&shared.store).capacity_job(id, None)? else {
        return Ok(());
    };
    if matches!(
        job.task.state,
        TaskState::Cancelled | TaskState::Denied | TaskState::Finished
    ) {
        return Ok(());
    }
    if let Some(launch) = job.task.launch {
        dispatch::reconcile(shared, &mut job, launch)?
    } else {
        placement::decide(shared, &mut job)?;
        if let Some(host) = job.task.decision.selected.clone() {
            dispatch::dispatch(shared, &mut job, host)?
        }
    }
    let delay = if job.task.state == TaskState::Running {
        job.failures = 0;
        1000
    } else {
        job.failures = job.failures.saturating_add(1);
        crate::queue::delay(job.failures.min(5) + 1).as_millis() as i64
    };
    let due = job
        .deadline_ms
        .filter(|_| !job.cancel)
        .map_or(now() + delay, |t| t.min(now() + delay));
    let store = lock(&shared.store);
    store.save_capacity(&mut job, due)?;
    if matches!(job.task.state, TaskState::Finished | TaskState::Cancelled) {
        store.capacity_released()?;
        let _ = shared.capacity_wake.try_send(());
    }
    Ok(())
}

pub(super) fn start(shared: Weak<Shared>, events: std::sync::mpsc::Receiver<()>) -> io::Result<()> {
    thread::Builder::new()
        .name("capacity".into())
        .spawn(move || {
            let mut queue = crate::queue::Queue::default();
            loop {
                let Some(s) = shared.upgrade() else { break };
                let _ = lock(&s.store).expire_preparations(now());
                if let Ok(due) = lock(&s.store).due_capacity(now()) {
                    for id in due {
                        queue.signal(id, false);
                    }
                }
                drop(s);
                while let Some(ticket) = queue.take(Instant::now()) {
                    let Some(s) = shared.upgrade() else { return };
                    let outcome = match step(&s, ticket.uid) {
                        Ok(()) => crate::queue::Outcome::Converged,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            crate::queue::Outcome::Converged
                        }
                        Err(_) => crate::queue::Outcome::Transient,
                    };
                    queue.finish(ticket, outcome, Instant::now());
                }
                if matches!(
                    events.recv_timeout(Duration::from_millis(500)),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                ) {
                    break;
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests;
