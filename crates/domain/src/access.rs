//! Per-session observer/writer access grants and revocation rules. Pure domain logic.

use crate::session::SessionId;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// Monotonic, never-reused grant identifier rendered as `g<n>` (e.g. `g1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrantId(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseGrantIdError(pub String);

impl fmt::Display for ParseGrantIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid grant id {:?}", self.0)
    }
}

impl std::error::Error for ParseGrantIdError {}

impl GrantId {
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "g{}", self.0)
    }
}

impl FromStr for GrantId {
    type Err = ParseGrantIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s
            .strip_prefix('g')
            .ok_or_else(|| ParseGrantIdError(s.to_owned()))?;
        if digits.is_empty()
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || digits.starts_with('0')
        {
            return Err(ParseGrantIdError(s.to_owned()));
        }
        digits
            .parse::<u64>()
            .ok()
            .filter(|&n| n >= 1)
            .map(Self)
            .ok_or_else(|| ParseGrantIdError(s.to_owned()))
    }
}

/// Non-empty authenticated actor identifier (for example `client:1` or `agent:w1:p2`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActorId(String);

impl ActorId {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.bytes().any(|b| b.is_ascii_control())
        {
            return Err(format!("invalid actor id {raw:?}"));
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Capability level granted to an actor on one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRole {
    /// May read snapshots, screens, and output streams; cannot inject PTY input.
    Observer,
    /// May observe AND inject PTY input until revoked.
    Writer,
}

impl AccessRole {
    pub const fn can_observe(self) -> bool {
        true
    }

    pub const fn can_write(self) -> bool {
        matches!(self, Self::Writer)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessGrant {
    pub id: GrantId,
    pub session: SessionId,
    pub actor: ActorId,
    pub role: AccessRole,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDenied {
    UnknownGrant,
    WrongSession,
    ObserverCannotWrite,
    Revoked,
}

impl fmt::Display for AccessDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownGrant => f.write_str("unknown access grant"),
            Self::WrongSession => f.write_str("grant does not belong to this session"),
            Self::ObserverCannotWrite => f.write_str("observer grant cannot inject input"),
            Self::Revoked => f.write_str("access grant has been revoked"),
        }
    }
}

impl std::error::Error for AccessDenied {}

/// Pure per-session authorization table.
#[derive(Debug, Clone)]
pub struct SessionAccess {
    session: SessionId,
    grants: BTreeMap<GrantId, AccessGrant>,
}

impl SessionAccess {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            grants: BTreeMap::new(),
        }
    }

    pub fn insert_grant(&mut self, id: GrantId, actor: ActorId, role: AccessRole) -> AccessGrant {
        let grant = AccessGrant {
            id,
            session: self.session,
            actor,
            role,
            revoked: false,
        };
        self.grants.insert(id, grant.clone());
        grant
    }

    pub fn revoke(&mut self, id: GrantId) -> bool {
        if let Some(g) = self.grants.get_mut(&id) {
            let was_active = !g.revoked;
            g.revoked = true;
            was_active
        } else {
            false
        }
    }

    pub fn check_observe(&self, id: GrantId, session: SessionId) -> Result<(), AccessDenied> {
        let g = self.grants.get(&id).ok_or(AccessDenied::UnknownGrant)?;
        if g.session != session {
            return Err(AccessDenied::WrongSession);
        }
        if g.revoked {
            return Err(AccessDenied::Revoked);
        }
        debug_assert!(g.role.can_observe());
        Ok(())
    }

    pub fn check_write(&self, id: GrantId, session: SessionId) -> Result<(), AccessDenied> {
        let g = self.grants.get(&id).ok_or(AccessDenied::UnknownGrant)?;
        if g.session != session {
            return Err(AccessDenied::WrongSession);
        }
        if g.revoked {
            return Err(AccessDenied::Revoked);
        }
        if !g.role.can_write() {
            return Err(AccessDenied::ObserverCannotWrite);
        }
        Ok(())
    }

    pub fn grants(&self) -> impl Iterator<Item = &AccessGrant> {
        self.grants.values()
    }
}
