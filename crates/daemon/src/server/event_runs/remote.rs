use super::*;
use crate::server::{capacity_tasks, delegation, mcp};
use crate::store::{flow_remote::Remote, flow_tickets::FlowTicket};
use std::sync::{Arc, Weak};

pub(super) fn launch(shared: &Arc<Shared>, t: &FlowTicket, remote: Remote) -> Outcome<()> {
    if remote.context.expires_ms <= now() {
        return Err((
            ErrorCode::PermissionDenied,
            "Remote context expired. Review a new attempt.".into(),
        ));
    }
    if remote.phase != "waiting" {
        return Err((
            ErrorCode::AmbiguousRecovery,
            "Remote ticket already has an owner".into(),
        ));
    }
    lock(&shared.store)
        .mark_flow_remote(t.attempt_uid, "waiting", now())
        .map_err(internal)
}

pub(in crate::server) fn start(weak: Weak<Shared>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("flow-peer-dispatch".into())
        .spawn(move || {
            loop {
                let Some(shared) = weak.upgrade() else { return };
                let outcome = advance(&shared);
                drop(shared);
                match outcome {
                    Ok(true) => continue,
                    Err(e) => eprintln!("remote flow dispatch: {e}"),
                    Ok(false) => {}
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        })?;
    Ok(())
}

fn advance(shared: &Shared) -> io::Result<bool> {
    let (ticket, run, state, remote) = {
        let db = lock(&shared.store);
        let Some((t, r, s)) = db.due_flow_remote(now())? else {
            return Ok(false);
        };
        let d = db
            .flow_remote(t)?
            .ok_or_else(|| io::Error::other("missing remote flow context"))?;
        db.mark_flow_remote(t, &d.phase, now() + 2_000)?;
        (t, r, s, d)
    };
    let context = &remote.context;
    let grant = lock(&shared.store)
        .context(context.attempt)
        .map_err(io::Error::other)?;
    let terminal = matches!(state.as_str(), "stopped" | "failed" | "done");
    if terminal
        || matches!(grant.state.as_str(), "expired" | "revoked")
        || remote.phase == "cancelling"
    {
        let claim = lock(&shared.store)
            .assignment_claim_record(context.assignment)
            .map_err(|e| io::Error::other(e.code()))?;
        lock(&shared.store)
            .revoke_context(context)
            .map_err(io::Error::other)?;
        let cancelled = match claim {
            None => true,
            Some(c) if c.phase.as_str() == "closed" => true,
            Some(_) => {
                let result = mcp::assignment_cancel(
                    shared,
                    context.workspace.parse().map_err(io::Error::other)?,
                    context.assignment.to_string(),
                    Some("flow_ticket_cancelled".into()),
                );
                let _ = delegation::call_peer(
                    shared,
                    &context.machine,
                    &poimen_protocol::delegation::DelegationRequest::ContextRevoke {
                        scope: Box::new(context.clone()),
                    },
                );
                result.is_ok_and(|r| r["stopped"] == true || r["phase"] == "closed")
            }
        };
        let db = lock(&shared.store);
        db.mark_flow_remote(
            ticket,
            if cancelled { "cancelled" } else { "cancelling" },
            now() + 2_000,
        )?;
        if !terminal && state != "stalled" {
            db.set_event_run_state(
                run,
                State::Stalled,
                Some("remote context revoked or expired"),
                now(),
            )?;
        }
        return Ok(true);
    }
    if remote.phase == "waiting" && state == "running" {
        if let Some(name) = &remote.policy {
            match capacity_tasks::prefer_local_flow(shared, context, name) {
                Ok(true) => {
                    lock(&shared.store).select_local_flow(ticket)?;
                    let _ = shared.flow_wake.try_send(());
                    return Ok(true);
                }
                Err(why) => {
                    lock(&shared.store).remote_wait_reason(ticket, why)?;
                    return Ok(true);
                }
                Ok(false) => {}
            }
        }
        if let Err(why) = capacity_tasks::scoped_peer_available(
            shared,
            &context.machine,
            &context.provider,
            &context.role,
        ) {
            lock(&shared.store).remote_wait_reason(ticket, why)?;
            return Ok(true);
        }
        let db = lock(&shared.store);
        if !db.begin_remote_if_available(ticket)? {
            return Ok(true);
        }
        drop(db);
        match mcp::context_launch(
            shared,
            context,
            &remote.confirmation,
            &remote.ceiling,
            Some(remote.node),
            Some(ticket),
        ) {
            Ok(()) => lock(&shared.store).mark_flow_remote(ticket, "running", now() + 500)?,
            Err((why, detail)) => {
                let db = lock(&shared.store);
                let claim = db
                    .assignment_claim_record(context.assignment)
                    .map_err(|e| io::Error::other(e.code()))?;
                if claim.is_none() && matches!(why, "peer_offline" | "resource_capacity") {
                    db.mark_flow_remote(ticket, "waiting", now() + 2_000)?;
                    db.remote_wait_reason(ticket, why)?;
                } else {
                    db.mark_flow_remote(ticket, "uncertain", now() + 2_000)?;
                    if db
                        .get_event_run(run)?
                        .is_some_and(|r| r.state == State::Running)
                    {
                        db.set_event_run_state(run, State::Stalled, Some(&detail), now())?;
                    }
                }
            }
        }
    } else if matches!(
        remote.phase.as_str(),
        "running" | "dispatching" | "uncertain"
    ) {
        let _ = delegation::context::collect(shared, context);
        let db = lock(&shared.store);
        if let Some(claim) = db
            .assignment_claim_record(context.assignment)
            .map_err(|e| io::Error::other(e.code()))?
        {
            if claim.attempt_uid != Some(context.attempt) || claim.destination != context.machine {
                return Err(io::Error::other("remote claim identity changed"));
            }
            if let Some(fence) = claim.fence
                && let Some(receipt) = db
                    .result_receipt(context.attempt, fence)
                    .map_err(|e| io::Error::other(e.code()))?
                && receipt.ack_confirmed
                && receipt.assignment_uid == context.assignment
                && receipt.destination == context.machine
                && receipt.origin == context.origin
                && state == "running"
                && let Err(err) = db.finish_remote_flow(ticket, run, &receipt, now())
            {
                db.event_transaction(|| {
                    db.mark_flow_remote(ticket, "finished", now())?;
                    db.set_event_run_state(
                        run,
                        State::Stalled,
                        Some(&format!("Rejected remote result: {err}")),
                        now(),
                    )
                })?;
            }
        } else if remote.phase == "dispatching" {
            db.mark_flow_remote(ticket, "uncertain", now() + 2_000)?;
            db.set_event_run_state(
                run,
                State::Stalled,
                Some("Unconfirmed remote dispatch. Review the attempt before retrying."),
                now(),
            )?;
        }
    }
    Ok(true)
}
