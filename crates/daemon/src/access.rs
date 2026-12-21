//! Conversion between validated access grants and the daemon and holder protocols.

use poimen_domain::access::{AccessGrant, AccessRole};
use poimen_protocol::holder::HolderRole;
use poimen_protocol::{AccessRoleInfo, GrantInfo};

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
