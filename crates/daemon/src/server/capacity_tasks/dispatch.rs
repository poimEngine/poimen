//! Only a StartPermit can cause a spawn. Persist the destination before offering,
//! then commit the exact fenced attempt before sending that permit. On a crash
//! the assignment ledger determines which side of the boundary was reached.
use super::*;
use crate::store::assignments::{
    AssignmentOffer, AssignmentPhase, ClaimAssignment, CommitStart, DEFAULT_CLAIM_TTL_MS,
};
use poimen_protocol::delegation::{LaunchId, StartPermit};

fn storage(e: crate::store::ResourceError) -> io::Error {
    io::Error::other(e.code())
}

fn workspace(job: &Job) -> io::Result<WorkspaceId> {
    job.task
        .workspace
        .parse()
        .map_err(|_| io::Error::other("invalid workspace"))
}

fn clear(job: &mut Job, state: TaskState, reason: &str) -> io::Result<()> {
    job.after_stop = None;
    job.task.launch = None;
    job.deadline_ms = None;
    job.task.decision.selected = None;
    finish(job, state, reason)
}

fn stop(shared: &Shared, job: &mut Job, state: TaskState, reason: &str) -> io::Result<()> {
    let launch = job.task.launch.ok_or(io::Error::other("missing launch"))?;
    // A confirmed external cancellation is never permission to retry. Only a
    // durable pre-commit abort or a fenced failed_before_start may requeue.
    job.after_stop = Some(state);
    lock(&shared.store).save_capacity(job, now())?;
    if mcp::assignment_cancel(
        shared,
        workspace(job)?,
        launch.assignment_uid.to_string(),
        Some(reason.into()),
    )
    .is_ok()
    {
        return clear(job, state, reason);
    }
    finish(
        job,
        if job.cancel {
            TaskState::CancelPending
        } else {
            TaskState::Reconciling
        },
        "awaiting fenced stop confirmation",
    )
}

pub(super) fn reconcile(shared: &Shared, job: &mut Job, launch: LaunchId) -> io::Result<()> {
    use AssignmentPhase::*;
    let record = lock(&shared.store)
        .assignment_claim_record(launch.assignment_uid)
        .map_err(storage)?;
    let Some(record) = record else {
        if launch.fence != 0 {
            return finish(job, TaskState::Reconciling, "missing assignment evidence");
        }
        // The process stopped after journaling intent but before offering.
        return clear(
            job,
            if job.cancel {
                TaskState::Cancelled
            } else {
                TaskState::Waiting
            },
            "no assignment offered",
        );
    };
    if job.deadline_ms.is_some_and(|t| t <= now()) {
        job.cancel = true
    }
    if job.cancel {
        return stop(
            shared,
            job,
            TaskState::Cancelled,
            "cancelled or duration reached",
        );
    }
    if let Some(next) = job.after_stop {
        return stop(shared, job, next, "retrying fenced stop");
    }
    if matches!(record.phase, Offered | Claimed) {
        return stop(
            shared,
            job,
            TaskState::Waiting,
            "reservation not committed or start disproved",
        );
    }
    if record.phase == Expired {
        return clear(job, TaskState::Waiting, "claim expired");
    }
    if record.phase == CancelPending {
        job.cancel = true;
        return stop(
            shared,
            job,
            TaskState::Cancelled,
            "assignment cancellation requested",
        );
    }
    if record.phase == Closed
        && lock(&shared.store)
            .result_receipt(launch.attempt_uid, launch.fence)
            .map_err(storage)?
            .is_none()
    {
        return clear(job, TaskState::Cancelled, "assignment cancelled");
    }
    let Ok(value) =
        mcp::remote_status_workspace(shared, &job.task.workspace, launch.assignment_uid)
    else {
        return finish(
            job,
            TaskState::Reconciling,
            "destination unreachable or result not verified",
        );
    };
    match value["state"].as_str() {
        Some("running") => {
            job.task.session = value["session"]
                .as_str()
                .and_then(|s| s.parse::<SessionId>().ok())
                .map(|s| s.to_string());
            finish(job, TaskState::Running, "holder confirmed")
        }
        Some("finished") if value["ack_confirmed"] == true => {
            job.task.result_uid = value["result_uid"].as_str().and_then(|v| v.parse().ok());
            finish(job, TaskState::Finished, "result verified and acknowledged")
        }
        Some("failed_before_start") => stop(
            shared,
            job,
            TaskState::Waiting,
            "destination confirmed no start",
        ),
        _ => finish(
            job,
            TaskState::Reconciling,
            "waiting for committed attempt or result acknowledgement",
        ),
    }
}

fn authorized(shared: &Shared, job: &Job, host: &str) -> io::Result<bool> {
    let active = lock(&shared.store).active_capacity(&job.spec.policy, job.task.request_id)?;
    Ok(report::config(shared)
        .is_some_and(|cfg| placement::policy_block(&cfg, job, host, active).is_none()))
}

pub(super) fn dispatch(shared: &Arc<Shared>, job: &mut Job, target: String) -> io::Result<()> {
    if !authorized(shared, job, &target)? {
        return clear(
            job,
            TaskState::ApprovalRequired,
            "policy changed before reservation",
        );
    }
    let mut stream = if target == "local" {
        delegation::local_stream(shared)?
    } else {
        match delegation::open_peer(shared, &target) {
            Ok(s) => s,
            Err(_) => return clear(job, TaskState::Waiting, "destination disconnected"),
        }
    };
    let authority = delegation::local_machine_id(shared);
    let mut launch = LaunchId {
        assignment_uid: Uuid::now_v7(),
        attempt_uid: Uuid::now_v7(),
        fence: 0,
        request_id: Uuid::now_v7(),
    };
    job.task.launch = Some(launch);
    let claimed = {
        let mut db = lock(&shared.store);
        db.save_capacity(job, now())?;
        let id = job.task.request_id;
        db.offer_assignment(
            "capacity",
            Uuid::now_v7(),
            &authority,
            AssignmentOffer {
                uid: launch.assignment_uid,
                workspace: job.task.workspace.clone(),
                name: job.spec.name.clone(),
                run_uid: id,
                node_uid: id,
                target: target.clone(),
                memory_bytes: job.task.decision.demand_bytes,
                cpu_millis: job.spec.requirements.cpu_millis.unwrap_or(0),
                input_revision: Some("capacity-v1".into()),
            },
        )
        .map_err(storage)?;
        let claimed = db
            .claim_assignment(
                &target,
                Uuid::now_v7(),
                &authority,
                ClaimAssignment {
                    uid: launch.assignment_uid,
                    requester_peer: target.clone(),
                    expected_version: 1,
                    attempt_uid: launch.attempt_uid,
                    claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                    now_ms: now(),
                },
            )
            .map_err(storage)?;
        launch.fence = claimed.fence;
        job.task.launch = Some(launch);
        db.save_capacity(job, now())?;
        claimed
    };
    let request = DelegationRequest::CapacityLaunch {
        launch,
        workspace: job.task.workspace.clone(),
        name: job.spec.name.clone(),
        task: job.spec.prompt.clone(),
        memory_mib: job.spec.memory_mib,
        requirements: job.spec.requirements.clone(),
    };
    let prepared = write_frame(&mut stream, &request)
        .ok()
        .and_then(|_| read_frame::<_, DelegationReply>(&mut stream).ok());
    match prepared {
        Some(DelegationReply::Prepared { launch: id }) if id == launch => {}
        Some(DelegationReply::Refused { code, .. }) => {
            let (state, why) = match code.as_str() {
                "zero_quota" | "forbidden" => (
                    TaskState::ApprovalRequired,
                    "execution permission withdrawn",
                ),
                "invalid_request" | "invalid_state" | "unavailable_provider" => {
                    (TaskState::Denied, "destination rejected request")
                }
                _ => (TaskState::Waiting, "destination refused reservation"),
            };
            return stop(shared, job, state, why);
        }
        _ => {
            return stop(
                shared,
                job,
                TaskState::Waiting,
                "disconnected before commit",
            );
        }
    }
    finish(job, TaskState::Reserved, "destination prepared")?;
    lock(&shared.store).save_capacity(job, now())?;
    if !authorized(shared, job, &target)? {
        return stop(
            shared,
            job,
            TaskState::ApprovalRequired,
            "policy changed before commit",
        );
    }
    {
        let mut db = lock(&shared.store);
        // CAS against the operator's cancel and hold the writer through commit.
        job.deadline_ms = Some(now() + job.spec.duration_secs as i64 * 1000);
        finish(
            job,
            TaskState::Reconciling,
            "awaiting start acknowledgement",
        )?;
        db.save_capacity(job, now())?;
        db.commit_assignment_start(
            &target,
            launch.request_id,
            &authority,
            CommitStart {
                uid: launch.assignment_uid,
                requester_peer: target.clone(),
                expected_version: claimed.resource_version,
                attempt_uid: launch.attempt_uid,
                fence: launch.fence,
                now_ms: now(),
            },
        )
        .map_err(storage)?;
    }
    if write_frame(&mut stream, &StartPermit { committed: launch }).is_err() {
        return Ok(());
    }
    match read_frame::<_, DelegationReply>(&mut stream) {
        Ok(DelegationReply::Launched {
            assignment_uid,
            attempt_uid,
            fence,
            session_id,
            ..
        }) if (assignment_uid, attempt_uid, fence)
            == (launch.assignment_uid, launch.attempt_uid, launch.fence)
            && session_id.parse::<SessionId>().is_ok() =>
        {
            job.task.session = Some(session_id);
            finish(job, TaskState::Running, "holder confirmed")
        }
        Ok(DelegationReply::Refused { code, .. })
            if matches!(code.as_str(), "zero_quota" | "forbidden") =>
        {
            stop(
                shared,
                job,
                TaskState::ApprovalRequired,
                "permission revoked at commit",
            )
        }
        _ => Ok(()), // Reconcile only against this assignment, even after restart.
    }
}
