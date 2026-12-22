//! Withdraw a failed handoff without restarting the daemon. Only failed
//! withdrawals enter this queue. The SQLite intent still covers crashes.
use super::{Shared, lock};
use crate::holder_client::{retry_withdrawal, revoke_holder_access};
use crate::queue::delay;
use poimen_domain::access::GrantId;
use poimen_domain::session::SessionId;
use std::{collections::BTreeMap, io, path::Path, sync::Weak, time::Instant};

type Key = (SessionId, GrantId);
#[derive(Default)]
pub(super) struct Pending(BTreeMap<Key, (Instant, u8)>);

impl Pending {
    pub(super) fn schedule(&mut self, key: Key, failures: u8) {
        self.0
            .entry(key)
            .or_insert_with(|| (Instant::now() + delay(failures), failures));
    }

    fn due(&mut self) -> Option<(Key, u8)> {
        let (&key, &(when, failures)) = self.0.iter().min_by_key(|(_, (when, _))| *when)?;
        if when > Instant::now() {
            return None;
        }
        self.0.remove(&key);
        Some((key, failures))
    }
}

pub(super) fn withdraw(
    shared: &Shared,
    dir: &Path,
    session: SessionId,
    id: GrantId,
) -> io::Result<()> {
    let result = revoke_holder_access(dir, session, &id.to_string())
        .and_then(|_| lock(&shared.store).finish_revocation(id));
    let mut pending = lock(&shared.withdrawals);
    if result.is_err() {
        pending.schedule((session, id), 0);
    } else {
        pending.0.remove(&(session, id));
    }
    result
}

/// Bound background work to one due grant per recovery pass. Never keep
/// the writer, registry or queue locked while talking to the holder.
pub(super) fn retry_one(weak: &Weak<Shared>) {
    let Some(shared) = weak.upgrade() else { return };
    let Some((key, failures)) = lock(&shared.withdrawals).due() else {
        return;
    };
    drop(shared);
    if retry(weak, key).is_err()
        && let Some(shared) = weak.upgrade()
    {
        lock(&shared.withdrawals).schedule(key, failures.saturating_add(1));
    }
}

fn retry(weak: &Weak<Shared>, (session, id): Key) -> io::Result<()> {
    let Some(shared) = weak.upgrade() else {
        return Ok(());
    };
    if !lock(&shared.store).withdrawal_pending(session, id)? {
        return Ok(());
    }
    let (dir, holder, child) = {
        let reg = lock(&shared.registry);
        let Some(entry) = reg.sessions.get(&session) else {
            drop(reg);
            lock(&shared.store).finish_revocation(id)?;
            return Ok(());
        };
        if entry.session.state().is_final() {
            let holder_gone = entry.holder.as_ref().is_none_or(|h| h.gone());
            drop(reg);
            if holder_gone {
                lock(&shared.store).finish_revocation(id)?;
                return Ok(());
            }
            return Err(io::Error::other("final session holder still running"));
        }
        let (Some(holder), Some(child)) = (entry.holder.clone(), entry.child_pid) else {
            return Err(io::Error::other("holder not yet confirmed"));
        };
        (entry.dir.clone(), holder, child)
    };
    drop(shared);
    retry_withdrawal(&dir, session, &id.to_string(), &holder, child)?;
    if let Some(shared) = weak.upgrade() {
        lock(&shared.store).finish_revocation(id)?;
    }
    Ok(())
}
