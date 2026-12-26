//! FIFO admission: sample outside the gate, then check and reserve one launch.
use super::{Registry, SessionEntry, Shared, lock};
use crate::topology_state::{PersistedTopology, save_persisted_topology};
use crate::transport::{session_dir, socket_path};
use poimen_domain::session::{Event, Owner, Session, SessionId};
use poimen_domain::topology::{PaneContext, TabId, WorkspaceId};
use poimen_protocol::{ErrorCode, SessionTopology};
use poimen_sdk::{AdmissionDecision, AdmissionRequest};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use uuid::Uuid;

impl Registry {
    fn admission_targets(&self) -> Vec<crate::admission::Candidate> {
        self.sessions
            .iter()
            .filter(|(_, e)| !e.session.state().is_final())
            .map(|(&id, e)| crate::admission::Candidate {
                id,
                reservation: e.reservation.clone(),
                dir: e.dir.clone(),
                holder: e.holder.clone(),
                child: e.child_pid,
                attempt: e.attempt,
                state: e.session.state().clone(),
            })
            .collect()
    }
}

// Abort paths (including disconnects and topology errors) relinquish their
// ticket. A successful reserve removes it in the SQLite transaction instead.
struct Turn<'a> {
    shared: &'a Shared,
    queued: Option<Uuid>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(uid) = self.queued {
            let _ = lock(&self.shared.store).dequeue(uid);
        }
        self.shared.advanced.notify_all();
    }
}

impl Shared {
    /// Read the memory admission would read, holding the registry only to list the sessions.
    pub(super) fn resources(&self) -> poimen_protocol::ResponseBody {
        let targets = lock(&self.registry).admission_targets();
        let plugins = lock(&self.plugins.pids).clone();
        let deadline = Instant::now() + Duration::from_millis(750);
        let (machine, sessions) = crate::admission::survey(&targets, &plugins, deadline);
        poimen_protocol::ResponseBody::Resources { machine, sessions }
    }
}

pub(super) struct Launch {
    pub uid: Uuid,
    pub id: SessionId,
    pub dir: PathBuf,
    pub ctx: PaneContext,
}
impl Launch {
    /// Give the reservation back. Nothing was started.
    pub(super) fn abandon(self, shared: &Shared, reason: &str) {
        let mut reg = lock(&shared.registry);
        if let Some(entry) = reg.sessions.get_mut(&self.id) {
            let _ = entry.session.apply(Event::StartFailed);
        }
        reg.topology.close_pane(self.ctx.pane);
        shared.identity_ready.notify_all();
        let _ = lock(&shared.store).release(self.uid, Some(reason));
    }
}

fn fail<T>(code: ErrorCode, message: impl Into<String>) -> Result<T, (ErrorCode, String)> {
    Err((code, message.into()))
}

pub(super) enum Caller<'a> {
    Client(&'a UnixStream),
    Pattern(Uuid),
    /// A turn that was already accepted.
    Turn,
}
impl Caller<'_> {
    fn cancelled(&self, shared: &Shared) -> bool {
        match self {
            Self::Client(conn) => poimen_local::disconnected(*conn).unwrap_or(true),
            Self::Pattern(id) => !lock(&shared.store).pattern_live(*id).unwrap_or(false),
            Self::Turn => false,
        }
    }
}

pub(super) fn reserve(
    shared: &Shared,
    requester: Caller<'_>,
    request_id: Option<&str>,
    digest: &str,
    reservation: AdmissionRequest,
    workspace: Option<WorkspaceId>,
    tab: Option<TabId>,
) -> Result<Launch, (ErrorCode, String)> {
    let mut report = crate::admission::Report::new();
    let deadline = report.start + Duration::from_millis(750);
    let mut turn = Turn {
        shared,
        queued: None,
    };
    let mut permit = lock(&shared.admission);
    let mut slot = match lock(&shared.store).slot(request_id, digest) {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            return fail(
                ErrorCode::IdempotencyConflict,
                "queued request_id has different arguments",
            );
        }
        Err(e) => return fail(ErrorCode::Internal, e.to_string()),
    };
    if let Caller::Pattern(id) = requester {
        // The Run writer already reserved the attempt. This same identity is
        // unique in the queue, launch journal, policy and verified delivery.
        slot.uid = id;
        // A restart can leave the original, still-valid FIFO ticket behind.
        // Rejoin it by the writer-assigned UID rather than enqueueing twice.
        slot.queued = lock(&shared.store)
            .queue_head(id)
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?
            .is_some();
    }
    let uid = slot.uid;
    // What a caller is told if the time runs out before anything is measured, as when the disk is
    // slow to take the ticket.
    let mut reason = format!("queued: resource_capacity ({})", report.reason);
    // Establish FIFO order before releasing the lock for potentially slow
    // telemetry. Only the head polls. Other clients can join or cancel.
    if !slot.queued {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if remaining == 0 {
            return fail(ErrorCode::ResourceCapacity, reason);
        }
        match lock(&shared.store).enqueue(uid, request_id, digest, remaining) {
            Ok(true) => slot.queued = true,
            Ok(false) => {
                report.reason = "queue full";
                return fail(ErrorCode::ResourceCapacity, reason);
            }
            Err(e) => return fail(ErrorCode::Internal, e.to_string()),
        }
    }
    turn.queued = Some(uid);
    let degraded;
    let mut reg = loop {
        if requester.cancelled(shared) {
            report.outcome = "cancelled";
            report.reason = "disconnected";
            return fail(ErrorCode::ResourceCapacity, "queued caller disconnected");
        }
        slot.first = match lock(&shared.store).queue_head(uid) {
            Ok(Some(first)) if Instant::now() < deadline => first,
            Ok(_) => return fail(ErrorCode::ResourceCapacity, reason),
            Err(e) => return fail(ErrorCode::Internal, e.to_string()),
        };
        if slot.first {
            let targets = lock(&shared.registry).admission_targets();
            let mut cache = std::mem::take(&mut *permit);
            drop(permit);
            let measurement = cache.measure(&reservation, &targets, deadline);
            permit = lock(&shared.admission);
            // The original durable ticket can expire before a resumed
            // client's local deadline. Do not overwrite another head's cache.
            match lock(&shared.store).queue_head(uid) {
                Ok(Some(true)) if Instant::now() < deadline => {}
                Ok(_) => return fail(ErrorCode::ResourceCapacity, reason),
                Err(e) => return fail(ErrorCode::Internal, e.to_string()),
            }
            *permit = cache;
            // Keep the registry locked between revalidation and inserting
            // Starting. Even an unconfirmed start consumes its reservation.
            let reg = lock(&shared.registry);
            if targets != reg.admission_targets() {
                report.reason = "reservations changed";
                reason = "queued: resource_capacity (reservations changed)".into();
                continue;
            }
            report.age = None;
            report.reused = 0;
            match measurement {
                Ok(mut batch) if batch.oldest.elapsed() < crate::admission::MAX_AGE => {
                    batch.charge(&lock(&shared.plugins.pids));
                    let (floor, decision) = batch.decide(&reservation, shared.governor.as_ref());
                    report.age = Some(batch.oldest.elapsed());
                    report.reused = batch.reused;
                    report.reason = floor.unwrap_or("policy");
                    match decision {
                        AdmissionDecision::Allow if floor.is_none() => {
                            if batch.oldest.elapsed() >= crate::admission::MAX_AGE {
                                report.reason = "sample expired";
                                continue;
                            }
                            degraded = batch.degraded();
                            break reg;
                        }
                        AdmissionDecision::Allow => {}
                        AdmissionDecision::Queue { reason: why } => reason = why,
                        AdmissionDecision::Deny { reason: why } => {
                            report.outcome = "denied";
                            return fail(ErrorCode::ResourceDenied, why);
                        }
                    }
                }
                Ok(batch) => {
                    report.reason = "sample expired";
                    report.age = Some(batch.oldest.elapsed());
                    report.reused = batch.reused;
                }
                Err(detail) => report.reason = detail,
            }
            if report.reason != "policy" {
                reason = format!("queued: resource_capacity ({})", report.reason);
            }
            let _ = shared.refresh.try_send(());
        } else {
            report.reason = "earlier request";
            reason = "queued: resource_capacity (earlier request)".into();
        }
        let delay =
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now()));
        permit = shared
            .advanced
            .wait_timeout(permit, delay)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    };
    if requester.cancelled(shared) {
        report.outcome = "cancelled";
        report.reason = "disconnected";
        return fail(ErrorCode::ResourceCapacity, "queued caller disconnected");
    }
    report.outcome = "failed";
    report.reason = "reservation";
    let (id, dir, ctx) = {
        let id = SessionId::new(reg.next_id);
        let before = reg.topology.counters();
        let loc = match reg.topology.allocate_pane(workspace, tab, id) {
            Ok(loc) => loc,
            Err(e) => return fail(ErrorCode::InvalidRequest, e.to_string()),
        };
        reg.next_id += 1;
        let machine = reg.topology.machine().clone();
        let persisted = PersistedTopology::from_state(&reg.topology, reg.next_id);
        if let Err(e) = save_persisted_topology(&shared.cfg.runtime_dir, &persisted) {
            reg.topology.close_pane(loc.pane);
            reg.topology.discard_unpublished(before);
            return fail(
                ErrorCode::Internal,
                format!("failed to persist topology: {e}"),
            );
        }
        let session_topo = SessionTopology {
            machine: machine.clone(),
            workspace: loc.workspace,
            tab: loc.tab,
            pane: loc.pane,
        };
        match lock(&shared.store).reserve(
            &slot,
            id,
            request_id,
            digest,
            &reservation,
            &session_topo,
        ) {
            Ok(true) => {}
            result => {
                reg.topology.close_pane(loc.pane);
                return match result {
                    Err(e) => fail(
                        ErrorCode::Internal,
                        format!("failed to reserve session: {e}"),
                    ),
                    _ => fail(ErrorCode::ResourceCapacity, reason),
                };
            }
        }
        let ctx = PaneContext::new(
            machine,
            loc.workspace,
            loc.tab,
            loc.pane,
            socket_path(&shared.cfg.runtime_dir).display().to_string(),
        );
        let dir = session_dir(&shared.cfg.runtime_dir, id);
        reg.sessions.insert(
            id,
            SessionEntry {
                session: Session::new(id, Owner(shared.cfg.owner_uid)),
                reservation,
                dir: dir.clone(),
                child_pid: None,
                child_birth: None,
                holder: None,
                attempt: Some(uid),
                topology: Some(session_topo),
            },
        );
        (id, dir, ctx)
    };

    turn.queued = None;
    report.outcome = "reserved";
    report.reason = if degraded {
        "unmeasured first terminal"
    } else {
        "capacity"
    };
    Ok(Launch { uid, id, dir, ctx })
}
