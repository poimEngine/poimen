//! Remote interactive single-writer authority & bounded leases (P20, #166, A17/A21/A26).
//!
//! Enforces strict single-writer exclusivity per `SessionId`:
//! - When two users/peers compete for input on the same terminal session, exactly ONE writer
//!   acquires and retains the active lease.
//! - Explicit write takeover atomically revokes the displaced writer's lease and invokes its
//!   revocation hook (closing its stream and revoking its holder grant) while leaving the
//!   underlying process running under local authority.
//! - Revoking interactive control immediately closes the active writer without stopping the
//!   process.
//! - Every remote interactive write lease is bounded by [`MAX_INTERACTIVE_GRANT_TTL_MS`] (5 min,
//!   A26) and requires explicit renewal.
use poimen_domain::session::SessionId;
use std::collections::HashMap;
use std::sync::Mutex;

/// Maximum lifetime of a remote interactive write lease without explicit renewal (5 min, A26).
pub const MAX_INTERACTIVE_GRANT_TTL_MS: i64 = 300_000;

/// Public snapshot of an active exclusive writer lease on a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterLease {
    pub session: SessionId,
    pub actor: String,
    pub grant_id: String,
    pub lease_epoch: u64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterAcquireError {
    /// Another actor currently holds the exclusive writer lease for this session.
    Busy {
        holder_actor: String,
        holder_lease_epoch: u64,
    },
    /// Actor identifier was empty or whitespace.
    InvalidActor,
    /// Requested TTL was `<= 0` or exceeded [`MAX_INTERACTIVE_GRANT_TTL_MS`].
    InvalidTtl,
    /// Renewal targeted a missing, expired, or superseded lease.
    LeaseNotActive,
}

impl WriterAcquireError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Busy { .. } => "writer_busy",
            Self::InvalidActor => "invalid_actor",
            Self::InvalidTtl => "invalid_ttl",
            Self::LeaseNotActive => "lease_not_active",
        }
    }
}

type RevokeHook = Box<dyn FnOnce() + Send + 'static>;

struct ActiveEntry {
    lease: WriterLease,
    on_revoke: Option<RevokeHook>,
}

#[derive(Default)]
struct Inner {
    next_epoch: u64,
    leases: HashMap<SessionId, ActiveEntry>,
}

/// Thread-safe single-writer lease registry shared by remote terminal hosts and auth handlers.
#[derive(Default)]
pub struct WriterRegistry {
    inner: Mutex<Inner>,
}

impl WriterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn validate(actor: &str, ttl_ms: i64) -> Result<(), WriterAcquireError> {
        if actor.trim().is_empty() {
            return Err(WriterAcquireError::InvalidActor);
        }
        if ttl_ms <= 0 || ttl_ms > MAX_INTERACTIVE_GRANT_TTL_MS {
            return Err(WriterAcquireError::InvalidTtl);
        }
        Ok(())
    }

    fn prune_expired_locked(inner: &mut Inner, now_ms: i64) -> Vec<RevokeHook> {
        let expired_sessions: Vec<SessionId> = inner
            .leases
            .iter()
            .filter(|(_, entry)| entry.lease.expires_at_ms <= now_ms)
            .map(|(s, _)| *s)
            .collect();
        let mut hooks = Vec::new();
        for s in expired_sessions {
            if let Some(mut removed) = inner.leases.remove(&s)
                && let Some(hook) = removed.on_revoke.take()
            {
                hooks.push(hook);
            }
        }
        hooks
    }

    /// Acquire exclusive writer control for `session` if no non-expired writer currently holds it.
    /// When two actors race concurrently, strictly ONE succeeds and the other receives
    /// [`WriterAcquireError::Busy`].
    pub fn acquire_writer(
        &self,
        session: SessionId,
        actor: impl Into<String>,
        grant_id: impl Into<String>,
        now_ms: i64,
        ttl_ms: i64,
        on_revoke: Option<RevokeHook>,
    ) -> Result<WriterLease, WriterAcquireError> {
        let actor = actor.into();
        let grant_id = grant_id.into();
        Self::validate(&actor, ttl_ms)?;

        let (result, expired_hooks) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let expired_hooks = Self::prune_expired_locked(&mut inner, now_ms);
            if let Some(existing) = inner.leases.get(&session) {
                (
                    Err(WriterAcquireError::Busy {
                        holder_actor: existing.lease.actor.clone(),
                        holder_lease_epoch: existing.lease.lease_epoch,
                    }),
                    expired_hooks,
                )
            } else {
                inner.next_epoch += 1;
                let lease = WriterLease {
                    session,
                    actor,
                    grant_id,
                    lease_epoch: inner.next_epoch,
                    expires_at_ms: now_ms.saturating_add(ttl_ms),
                };
                inner.leases.insert(
                    session,
                    ActiveEntry {
                        lease: lease.clone(),
                        on_revoke,
                    },
                );
                (Ok(lease), expired_hooks)
            }
        };

        for hook in expired_hooks {
            hook();
        }
        result
    }

    /// Authorized explicit write takeover: revokes any previous writer for `session` (firing its
    /// revocation hook outside the lock) and installs the new single writer atomically.
    pub fn takeover_writer(
        &self,
        session: SessionId,
        actor: impl Into<String>,
        grant_id: impl Into<String>,
        now_ms: i64,
        ttl_ms: i64,
        on_revoke: Option<RevokeHook>,
    ) -> Result<(WriterLease, Option<WriterLease>), WriterAcquireError> {
        let actor = actor.into();
        let grant_id = grant_id.into();
        Self::validate(&actor, ttl_ms)?;

        let (lease, displaced, hooks) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut hooks = Self::prune_expired_locked(&mut inner, now_ms);
            let displaced = if let Some(mut old) = inner.leases.remove(&session) {
                if let Some(hook) = old.on_revoke.take() {
                    hooks.push(hook);
                }
                Some(old.lease)
            } else {
                None
            };
            inner.next_epoch += 1;
            let lease = WriterLease {
                session,
                actor,
                grant_id,
                lease_epoch: inner.next_epoch,
                expires_at_ms: now_ms.saturating_add(ttl_ms),
            };
            inner.leases.insert(
                session,
                ActiveEntry {
                    lease: lease.clone(),
                    on_revoke,
                },
            );
            (lease, displaced, hooks)
        };

        for hook in hooks {
            hook();
        }
        Ok((lease, displaced))
    }

    /// Explicitly renew an active writer lease (bounded by [`MAX_INTERACTIVE_GRANT_TTL_MS`]).
    pub fn renew_writer(
        &self,
        session: SessionId,
        actor: &str,
        lease_epoch: u64,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<WriterLease, WriterAcquireError> {
        Self::validate(actor, ttl_ms)?;
        let (result, expired_hooks) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let expired_hooks = Self::prune_expired_locked(&mut inner, now_ms);
            let res = match inner.leases.get_mut(&session) {
                Some(entry)
                    if entry.lease.actor == actor && entry.lease.lease_epoch == lease_epoch =>
                {
                    entry.lease.expires_at_ms = now_ms.saturating_add(ttl_ms);
                    Ok(entry.lease.clone())
                }
                _ => Err(WriterAcquireError::LeaseNotActive),
            };
            (res, expired_hooks)
        };
        for hook in expired_hooks {
            hook();
        }
        result
    }

    /// Update the `grant_id` recorded on an active lease once the holder confirms its grant.
    pub fn bind_grant_id(&self, session: SessionId, lease_epoch: u64, grant_id: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.leases.get_mut(&session)
            && entry.lease.lease_epoch == lease_epoch
        {
            entry.lease.grant_id = grant_id;
            return true;
        }
        false
    }

    /// Voluntarily release the writer lease for `session` only if `lease_epoch` is still current.
    /// Does NOT fire `on_revoke` (normal stream shutdown already cleans up its own holder grant).
    pub fn release_writer(&self, session: SessionId, lease_epoch: u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner
            .leases
            .get(&session)
            .is_some_and(|e| e.lease.lease_epoch == lease_epoch);
        if matches {
            inner.leases.remove(&session);
        }
        matches
    }

    /// Revoke interactive write control for `session`, invoking its revocation hook so the remote
    /// writer stream closes immediately while the underlying process remains under local authority.
    pub fn revoke_writer(&self, session: SessionId) -> Option<WriterLease> {
        let removed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.leases.remove(&session)
        };
        if let Some(mut entry) = removed {
            if let Some(hook) = entry.on_revoke.take() {
                hook();
            }
            Some(entry.lease)
        } else {
            None
        }
    }

    /// Revoke all interactive writer leases held by `actor` (e.g., when revoking peer access).
    pub fn revoke_actor(&self, actor: &str) -> Vec<WriterLease> {
        let removed: Vec<ActiveEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let sessions: Vec<SessionId> = inner
                .leases
                .iter()
                .filter(|(_, e)| e.lease.actor == actor)
                .map(|(s, _)| *s)
                .collect();
            sessions
                .into_iter()
                .filter_map(|s| inner.leases.remove(&s))
                .collect()
        };
        let mut leases = Vec::with_capacity(removed.len());
        for mut entry in removed {
            if let Some(hook) = entry.on_revoke.take() {
                hook();
            }
            leases.push(entry.lease);
        }
        leases
    }

    /// Return the currently active (non-expired) writer for `session`, if any.
    pub fn active_writer(&self, session: SessionId, now_ms: i64) -> Option<WriterLease> {
        let (active, expired_hooks) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let expired_hooks = Self::prune_expired_locked(&mut inner, now_ms);
            let active = inner.leases.get(&session).map(|e| e.lease.clone());
            (active, expired_hooks)
        };
        for hook in expired_hooks {
            hook();
        }
        active
    }
}
