//! Sample outside the gate, then check and reserve one launch.
mod gate;
use super::{Registry, SessionEntry, Shared, lock};
use crate::topology_state::{PersistedTopology, save_persisted_topology};
use crate::transport::{session_dir, socket_path};
pub(super) use gate::Gate;
use gate::Identity;
use poimen_domain::session::{Event, Owner, Session, SessionId};
use poimen_domain::topology::{PaneContext, TabId, WorkspaceId};
use poimen_local::deadline::monotonic_ms;
use poimen_protocol::{ErrorCode, SessionTopology};
use poimen_sdk::{AdmissionDecision, AdmissionRequest};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use uuid::Uuid;

impl Registry {
    pub(super) fn admission_targets(&self) -> Vec<crate::admission::Candidate> {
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

fn timeout(gate: &mut Gate, uid: Uuid, mut reason: String) -> (ErrorCode, String) {
    if let Some(detail) = gate.leave(uid, monotonic_ms().ok()) {
        reason.push(' ');
        reason.push_str(&detail);
    }
    (ErrorCode::ResourceCapacity, reason)
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(uid) = self.queued {
            let mut gate = lock(&self.shared.admission);
            gate.leave(uid, None);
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

#[derive(Clone, Copy)]
pub(super) enum Caller<'a> {
    Client(&'a UnixStream),
    Library {
        conn: &'a UnixStream,
        grant: &'a poimen_protocol::v2::context::Scope,
        scope: &'a poimen_protocol::library_mesh::Scope,
        uses_account: bool,
    },
    Event {
        run: Uuid,
        ticket: Uuid,
        max_sessions: u32,
    },
    EventSetup {
        run: Uuid,
        ticket: Uuid,
    },
    Pattern(Uuid),
    /// A turn that was already accepted.
    Turn,
}
impl<'a> From<&'a UnixStream> for Caller<'a> {
    fn from(conn: &'a UnixStream) -> Self {
        Self::Client(conn)
    }
}

impl Caller<'_> {
    fn library_allowed(&self, store: &crate::Store) -> bool {
        let Self::Library {
            grant,
            scope,
            uses_account,
            ..
        } = self
        else {
            return true;
        };
        store
            .dispatch_cancelled(grant.attempt)
            .is_ok_and(|cancelled| !cancelled)
            && store.check_lease(grant).is_ok()
            && store
                .library_rights(&grant.origin, scope)
                .is_ok_and(|rights| rights.execute && (!uses_account || rights.remote_account))
    }
    fn cancelled(&self, shared: &Shared) -> bool {
        match self {
            Self::Client(conn) => poimen_local::disconnected(*conn).unwrap_or(true),
            Self::Library { conn, .. } => {
                poimen_local::disconnected(*conn).unwrap_or(true)
                    || !self.library_allowed(&lock(&shared.store))
            }
            Self::Pattern(id) => !lock(&shared.store).pattern_live(*id).unwrap_or(false),
            Self::Event { run, ticket, .. } | Self::EventSetup { run, ticket } => {
                !lock(&shared.store)
                    .flow_claim_live(*run, *ticket)
                    .unwrap_or(false)
            }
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
    // Declare Turn before permit. On early return the guard must drop
    // first because Turn::drop acquires the same admission mutex.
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
    let stable_attempt = match requester {
        Caller::Pattern(id) | Caller::Event { ticket: id, .. } => Some(id),
        Caller::Library { grant, .. } => Some(grant.attempt),
        _ => None,
    };
    if let Some(id) = stable_attempt {
        // The Run writer already reserved the attempt. This same identity is
        // unique in the queue, launch journal, policy and verified delivery.
        slot.uid = id;
        // A restart can leave the original, still-valid FIFO ticket behind.
        // Rejoin it by the writer-assigned UID rather than enqueueing twice.
        slot.queued = lock(&shared.store)
            .queue_ticket(id)
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?
            .is_some();
    }
    let uid = slot.uid;
    // What a caller is told if the time runs out before anything is measured, as when the disk is
    // slow to take the ticket.
    let mut reason = format!("queued: resource_capacity ({})", report.reason);
    // Establish FIFO order before releasing the lock for potentially slow
    // telemetry. The head polls until a policy selects another live caller.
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
    let policy = shared.governor.admission_queue();
    let mut joining = policy.is_some();
    let degraded;
    let mut reg = loop {
        if requester.cancelled(shared) {
            report.outcome = "cancelled";
            report.reason = "disconnected";
            return fail(ErrorCode::ResourceCapacity, "queued caller disconnected");
        }
        let ticket = match lock(&shared.store).queue_ticket(uid) {
            Ok(Some(ticket)) if Instant::now() < deadline => ticket,
            Ok(_) => return Err(timeout(&mut permit, uid, reason)),
            Err(e) => return fail(ErrorCode::Internal, e.to_string()),
        };
        if joining {
            let identity = match requester {
                Caller::Pattern(id) | Caller::Event { ticket: id, .. } => {
                    Some(Identity::Pattern(id))
                }
                Caller::Client(_) | Caller::Library { .. } => {
                    request_id.map(|rid| Identity::Client(rid.to_owned()))
                }
                Caller::Turn | Caller::EventSetup { .. } => None,
            };
            let now = monotonic_ms().map_err(|e| (ErrorCode::Internal, e.to_string()))?;
            permit.join(
                uid,
                ticket,
                identity.map(|id| (id, digest.to_owned())),
                &reservation,
                now,
            );
            joining = false;
        }
        if permit.may_sample(uid, ticket.first) {
            let targets = lock(&shared.registry).admission_targets();
            let mut cache = std::mem::take(&mut permit.cache);
            drop(permit);
            let measurement = cache.measure(&reservation, &targets, deadline);
            // A framed holder can outlive its child until the last output is
            // acknowledged. The background List sweep may itself be waiting on
            // IPC. Reconcile only the failed session outside all locks, then let
            // the registry comparison below invalidate this sample and retry.
            if let Err(error) = &measurement
                && let Some(id) = error.refresh
                && let Some(left) = deadline.checked_duration_since(Instant::now())
                && !left.is_zero()
            {
                super::refresh_entry_with_timeout(
                    &shared.registry,
                    id,
                    left.min(crate::admission::MAX_AGE),
                );
            }
            permit = lock(&shared.admission);
            // The original durable ticket can expire before a resumed
            // client's local deadline. Do not overwrite another head's cache.
            match lock(&shared.store).queue_ticket(uid) {
                Ok(Some(current))
                    if current.position == ticket.position && Instant::now() < deadline => {}
                Ok(_) => return Err(timeout(&mut permit, uid, reason)),
                Err(e) => return fail(ErrorCode::Internal, e.to_string()),
            }
            permit.cache = cache;
            // Keep the registry locked between revalidation and inserting
            // Starting. Even an unconfirmed start consumes its reservation.
            let reg = lock(&shared.registry);
            if let Caller::Event { max_sessions, .. } = requester
                && reg
                    .sessions
                    .values()
                    .filter(|s| !s.session.state().is_final())
                    .count()
                    >= max_sessions as usize
            {
                return fail(ErrorCode::ResourceCapacity, "session quota reached");
            }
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
                    let (selected, handoff) = if let (Some(policy), Some(host)) =
                        (policy, batch.snapshot())
                    {
                        let now =
                            monotonic_ms().map_err(|e| (ErrorCode::Internal, e.to_string()))?;
                        let sampled = now.saturating_sub(batch.oldest.elapsed().as_millis() as u64);
                        let chosen = permit.select(policy, &host, &batch.sessions, sampled, now);
                        (chosen == Some(uid), chosen.is_some() && chosen != Some(uid))
                    } else {
                        // Only the FIFO head can use the unmeasured first-terminal fallback.
                        permit.resume_fifo();
                        (ticket.first, false)
                    };
                    report.age = Some(batch.oldest.elapsed());
                    report.reused = batch.reused;
                    if handoff {
                        // admit() can record an allowance. Only the chosen
                        // caller may ask for it after a handoff.
                        report.reason = "awaiting selection";
                        shared.advanced.notify_all();
                    } else {
                        let exempt = lock(&shared.store)
                            .terminal_event_run_sessions()
                            .unwrap_or_default();
                        let (floor, decision) = batch.decide_with_exempt(
                            &reservation,
                            shared.governor.as_ref(),
                            &exempt,
                        );
                        report.reason = floor.unwrap_or("policy");
                        match decision {
                            AdmissionDecision::Allow if selected && floor.is_none() => {
                                if batch.oldest.elapsed() >= crate::admission::MAX_AGE {
                                    report.reason = "sample expired";
                                    continue;
                                }
                                if policy.is_some() && !batch.degraded() {
                                    slot.selected = Some(ticket.position);
                                }
                                degraded = batch.degraded();
                                break reg;
                            }
                            AdmissionDecision::Allow if !selected => {
                                report.reason = "awaiting selection"
                            }
                            AdmissionDecision::Allow => {}
                            AdmissionDecision::Queue { reason: why } => reason = why,
                            AdmissionDecision::Deny { reason: why } => {
                                report.outcome = "denied";
                                return fail(ErrorCode::ResourceDenied, why);
                            }
                        }
                    }
                }
                Ok(batch) => {
                    report.reason = "sample expired";
                    report.age = Some(batch.oldest.elapsed());
                    report.reused = batch.reused;
                }
                Err(detail) => report.reason = detail.reason,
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
        let store = lock(&shared.store);
        if !requester.library_allowed(&store) {
            reg.topology.close_pane(loc.pane);
            return fail(
                ErrorCode::PermissionDenied,
                "library dispatch is no longer authorized",
            );
        }
        match store.reserve(&slot, id, request_id, digest, &reservation, &session_topo) {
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
                seen_at_ms: None,
                drain: None,
            },
        );
        (id, dir, ctx)
    };

    permit.leave(uid, None);
    turn.queued = None;
    report.outcome = "reserved";
    report.reason = if degraded {
        "unmeasured first terminal"
    } else {
        "capacity"
    };
    Ok(Launch { uid, id, dir, ctx })
}
