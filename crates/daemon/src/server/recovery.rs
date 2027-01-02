//! Pull uncertain starts by attempt UID using the same delayed queue as the
//! resource controllers. Never spawn, signal a PID, or hold the writer over IPC.
use super::{Shared, lock};
use crate::controllers::Outcome;
use crate::holder_client::{probe_with_timeout, revoke_holder_access, to_domain_exit};
use crate::queue::Queue;
use poimen_domain::session::{Event, SessionId};
use std::collections::BTreeMap;
use std::io;
use std::sync::Weak;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) fn start(weak: Weak<Shared>) -> std::io::Result<()> {
    thread::Builder::new().spawn(move || {
        let mut queue = Queue::default();
        let mut review = Instant::now();
        let mut collect_topics = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(250));
            let Some(shared) = weak.upgrade() else { break };
            let mut work = BTreeMap::new();
            let check_liveness = Instant::now() >= review;
            let mut running = vec![];
            {
                let reg = lock(&shared.registry);
                for (&id, entry) in &reg.sessions {
                    let Some(uid) = entry.attempt else { continue };
                    if entry.session.state().is_final()
                        || entry.holder.is_some() && entry.child_pid.is_none()
                    {
                        work.insert(uid, id);
                        queue.signal(uid, false);
                    } else if check_liveness && let Some(process) = entry.holder.clone() {
                        running.push((uid, id, process));
                    }
                }
            }
            // A natural exit must release its reservation even without List
            // calls. A live holder requires no status RPC for this sweep.
            if Instant::now() >= collect_topics {
                let collected =
                    lock(&shared.store).collect_expired_run_messages(super::topics::now_ms());
                collect_topics = Instant::now()
                    + Duration::from_secs(if matches!(collected, Ok(128)) { 1 } else { 30 });
                if let Err(e) = collected {
                    eprintln!("collect expired run messages: {e}");
                }
            }
            if check_liveness {
                let _ = super::event_runs::reconcile(&shared);
                review = Instant::now() + Duration::from_secs(2);
                for (uid, id, process) in running {
                    if process.gone() {
                        work.insert(uid, id);
                        queue.signal(uid, false);
                    }
                }
            }
            drop(shared);
            while let Some(ticket) = queue.take(Instant::now()) {
                let result = work
                    .get(&ticket.uid)
                    .map(|id| reconcile(&weak, *id, ticket.uid));
                let outcome = match result {
                    Some(Err(_)) => Outcome::Transient,
                    _ => Outcome::Converged,
                };
                queue.finish(ticket, outcome, Instant::now());
            }
            super::withdrawals::retry_one(&weak);
        }
    })?;
    Ok(())
}

fn reconcile(weak: &Weak<Shared>, id: SessionId, uid: Uuid) -> io::Result<()> {
    let Some(shared) = weak.upgrade() else {
        return Ok(());
    };
    let (path, holder, topology, child) = {
        let mut reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get_mut(&id).filter(|e| e.attempt == Some(uid)) else {
            return Ok(());
        };
        if entry.session.state().is_final() {
            lock(&shared.store).release(uid, None)?;
            let _ = shared.patterns.try_send(());
            lock(&shared.store).capacity_released()?;
            let _ = shared.capacity_wake.try_send(());
            entry.attempt = None;
            return Ok(());
        }
        let Some(holder) = entry.holder.clone() else {
            return Ok(());
        };
        (
            entry.dir.clone(),
            holder,
            entry.topology.clone(),
            entry.child_pid,
        )
    };
    drop(shared);
    if holder.gone() {
        if !crate::cleanup::may_retire(&path, id, holder.pid, child) {
            return Err(io::Error::other("cleanup incomplete after holder exit"));
        }
        let Some(shared) = weak.upgrade() else {
            return Ok(());
        };
        let mut reg = lock(&shared.registry);
        if let Some(entry) = reg.sessions.get_mut(&id).filter(|e| e.attempt == Some(uid)) {
            lock(&shared.store).release(uid, None)?;
            let _ = shared.patterns.try_send(());
            lock(&shared.store).capacity_released()?;
            let _ = shared.capacity_wake.try_send(());
            let starting = entry.child_pid.is_none();
            let _ = entry.session.apply(if starting {
                Event::StartFailed
            } else {
                Event::HolderLost
            });
            entry.attempt = None;
            if starting && let Some(t) = topology {
                reg.topology.close_pane(t.pane);
            }
            shared.identity_ready.notify_all();
        }
        return Ok(());
    }
    let (meta, status) = probe_with_timeout(&path, id, Duration::from_millis(250))?;
    holder.verify(meta.holder_pid)?;
    if meta.topology.is_some() && meta.topology != topology {
        return Err(io::Error::other("topology changed"));
    }
    let Some(shared) = weak.upgrade() else {
        return Ok(());
    };
    let stopping = crate::cleanup::pending(&path, id, holder.pid, meta.child_pid);
    let grants = lock(&shared.store).interrupted_grants(id)?;
    drop(shared);
    for grant in grants {
        revoke_holder_access(&path, id, &grant.to_string())?;
        let Some(shared) = weak.upgrade() else {
            return Ok(());
        };
        lock(&shared.store).finish_revocation(grant)?;
    }
    let Some(shared) = weak.upgrade() else {
        return Ok(());
    };
    let mut reg = lock(&shared.registry);
    if let Some(entry) = reg.sessions.get_mut(&id).filter(|e| e.attempt == Some(uid)) {
        lock(&shared.store).confirm(uid, &holder, meta.child_pid)?;
        let _ = entry.session.apply(Event::Started);
        entry.child_pid = Some(meta.child_pid);
        entry.child_birth = poimen_local::process_birth(meta.child_pid).ok();
        if stopping {
            let _ = entry.session.apply(Event::TerminateRequested);
        } else if let Some(exit) = status.exit {
            let _ = entry
                .session
                .apply(Event::ProcessExited(to_domain_exit(exit)));
            entry.drain = status.drain;
        }
        shared.identity_ready.notify_all();
    }
    Ok(())
}
