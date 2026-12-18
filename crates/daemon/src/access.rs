//! Per-session authorization tracking in the daemon, backed by `poimen_domain::access`.

use poimen_domain::access::{AccessGrant, AccessRole, ActorId, GrantId, SessionAccess};
use poimen_domain::session::SessionId;
use poimen_protocol::holder::HolderRole;
use poimen_protocol::{AccessRoleInfo, GrantInfo};
use std::collections::BTreeMap;

#[derive(Debug)]
pub(crate) struct DaemonAccess {
    next_grant: u64,
    sessions: BTreeMap<SessionId, SessionAccess>,
}

impl Default for DaemonAccess {
    fn default() -> Self {
        Self {
            next_grant: 1,
            sessions: BTreeMap::new(),
        }
    }
}

impl DaemonAccess {
    pub(crate) fn grant(
        &mut self,
        session: SessionId,
        actor: ActorId,
        role: AccessRole,
    ) -> AccessGrant {
        let id = GrantId::new(self.next_grant);
        self.next_grant += 1;
        let table = self
            .sessions
            .entry(session)
            .or_insert_with(|| SessionAccess::new(session));
        table.insert_grant(id, actor, role)
    }

    pub(crate) fn revoke(&mut self, session: SessionId, grant_id: GrantId) -> bool {
        self.sessions
            .get_mut(&session)
            .is_some_and(|t| t.revoke(grant_id))
    }

    pub(crate) fn list(&self, session: SessionId) -> Vec<GrantInfo> {
        let Some(table) = self.sessions.get(&session) else {
            return Vec::new();
        };
        table.grants().map(to_grant_info).collect()
    }
}

pub(crate) fn from_role_info(role: AccessRoleInfo) -> AccessRole {
    match role {
        AccessRoleInfo::Observer => AccessRole::Observer,
        AccessRoleInfo::Writer => AccessRole::Writer,
    }
}

pub(crate) fn to_role_info(role: AccessRole) -> AccessRoleInfo {
    match role {
        AccessRole::Observer => AccessRoleInfo::Observer,
        AccessRole::Writer => AccessRoleInfo::Writer,
    }
}

pub(crate) fn to_holder_role(role: AccessRole) -> HolderRole {
    match role {
        AccessRole::Observer => HolderRole::Observer,
        AccessRole::Writer => HolderRole::Writer,
    }
}

pub(crate) fn to_grant_info(grant: &AccessGrant) -> GrantInfo {
    GrantInfo {
        grant_id: grant.id.to_string(),
        session: grant.session,
        actor: grant.actor.to_string(),
        role: to_role_info(grant.role),
        revoked: grant.revoked,
    }
}
