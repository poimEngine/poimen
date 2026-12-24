//! Sample outside the registry. A fresh snapshot is required for every action.
use super::{Registry, lock};
use crate::admission::host;
use crate::holder_client::{query_for_admission, reclaim_history};
use poimen_domain::session::{SessionId, State};
use poimen_protocol::holder::HistoryAction;
use poimen_sdk::{ReclaimAction, ResourceGovernor, ResourceRole, SessionResourceSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

struct Target {
    dir: PathBuf,
    holder: u32,
    child: u32,
    role: ResourceRole,
    attached: bool,
}

pub(super) fn start(
    registry: Weak<Mutex<Registry>>,
    governor: Arc<dyn ResourceGovernor>,
    adopted: BTreeSet<SessionId>,
    plugins: Arc<Mutex<BTreeSet<u32>>>,
) -> std::io::Result<()> {
    if !governor.live_reclaim() {
        return Ok(());
    }
    thread::Builder::new().spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(2));
            let Some(reg) = registry.upgrade() else { break };
            let _ = tick(&reg, governor.as_ref(), &adopted, &plugins);
        }
    })?;
    Ok(())
}

fn tick(
    registry: &Mutex<Registry>,
    governor: &dyn ResourceGovernor,
    adopted: &BTreeSet<SessionId>,
    plugins: &Mutex<BTreeSet<u32>>,
) -> Option<()> {
    let targets: BTreeMap<_, _> = lock(registry)
        .sessions
        .iter()
        .filter(|(_, e)| !e.session.state().is_final())
        .map(|(&id, e)| {
            Some((
                id,
                Target {
                    dir: e.dir.clone(),
                    holder: e.holder.as_ref()?.pid,
                    child: e.child_pid?,
                    role: e.reservation.role,
                    attached: e.session.attached().next().is_some()
                        || e.session.state() != &State::Running,
                },
            ))
        })
        .collect::<Option<_>>()?;
    if targets.is_empty() {
        return None;
    }
    let mut overhead = host::rss(std::process::id())?;
    for &pid in lock(plugins).iter() {
        overhead = overhead.checked_add(host::rss(pid).unwrap_or(0))?;
    }
    let mut samples = Vec::with_capacity(targets.len());
    let mut eligible = BTreeMap::new();
    for (&id, t) in &targets {
        let status = query_for_admission(&t.dir, id).ok()?;
        if status.exit.is_some() {
            continue;
        }
        if status.child_pid != t.child {
            return None;
        }
        overhead = overhead.checked_add(host::rss(t.holder)?)?;
        let mut sample = SessionResourceSnapshot::from_holder_status(id, t.role, true, 0, &status);
        sample.effective_memory_bytes()?;
        // Never infer that unsaved work is absent. Do not select a session
        // adopted without its original trusted role after a daemon restart.
        sample.scrollback_bytes = None;
        if let Some(h) = status.history.as_deref()
            && !t.attached
            && !adopted.contains(&id)
            && h.primary
            && h.idle_secs >= 30
            && h.saved_lines == 0
            && h.grid_bytes >= 256 * 1024
        {
            sample.scrollback_bytes = Some(h.grid_bytes);
            sample.idle_secs = h.idle_secs;
            eligible.insert(id, (h.generation, h.revision));
        }
        samples.push(sample);
    }
    if eligible.is_empty() {
        return None;
    }
    let action = governor.plan_live_reclaim(&host::measure()?, &samples, overhead)?;
    let (id, kind) = match action {
        ReclaimAction::CompactScrollback {
            session,
            target_bytes,
            ..
        } => (session, HistoryAction::Compact { target_bytes }),
        ReclaimAction::SpillScrollbackToDisk { session, .. } => (session, HistoryAction::Spill),
        // Closure needs a separate, explicit decision.
        ReclaimAction::EvictIdle { .. } => return None,
    };
    let t = targets.get(&id)?;
    let &(generation, revision) = eligible.get(&id)?;
    if kind == HistoryAction::Spill && !matches!(t.role, ResourceRole::Idle | ResourceRole::Worker)
    {
        return None;
    }
    {
        let reg = lock(registry);
        let entry = reg.sessions.get(&id)?;
        if entry.holder.as_ref().map(|p| p.pid) != Some(t.holder)
            || entry.child_pid != Some(t.child)
            || entry.session.state() != &State::Running
            || entry.reservation.role != t.role
            || entry.session.attached().next().is_some()
        {
            return None;
        }
    }
    reclaim_history(&t.dir, id, t.child, generation, revision, kind).ok()
}
