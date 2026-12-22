//! Admission for every session launch. Starting entries in the registry are
//! reservations. Transition to a final state releases them without a second ledger.
pub(crate) mod host;
mod measurements;
use crate::store::attempts::Process;
pub(crate) use measurements::{Cache, MAX_AGE, Report};
use poimen_config::RoleResourceTier;
use poimen_domain::session::{SessionId, State};
use poimen_sdk::{AdmissionRequest, ResourceRole};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub id: SessionId,
    pub reservation: AdmissionRequest,
    pub dir: PathBuf,
    pub holder: Option<Process>,
    pub child: Option<u32>,
    pub attempt: Option<uuid::Uuid>,
    pub state: State,
}

pub(crate) fn request(name: Option<&str>) -> AdmissionRequest {
    let Some(name) = name else {
        return estimate(ResourceRole::Active);
    };
    // Never use POIMEN_RESOURCE_ROLE or project configuration to grant Lead.
    let config = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .and_then(|root| poimen_config::load(&root, None, poimen_local::current_uid()));
    let tier = config
        .as_ref()
        .ok()
        .and_then(|resolved| resolved.config.roles.get(name))
        .map(|spec| spec.resource_role);
    estimate(match tier {
        Some(RoleResourceTier::Lead) => ResourceRole::Lead,
        Some(RoleResourceTier::Active) => ResourceRole::Active,
        Some(RoleResourceTier::Idle) => ResourceRole::Idle,
        _ => ResourceRole::Worker,
    })
}

pub(crate) fn estimate(role: ResourceRole) -> AdmissionRequest {
    let mib = match role {
        ResourceRole::Lead => 256,
        ResourceRole::Active | ResourceRole::Worker => 128,
        ResourceRole::Idle => 64,
    };
    AdmissionRequest {
        role,
        estimated_bytes: mib << 20,
    }
}
