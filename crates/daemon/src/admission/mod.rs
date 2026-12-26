//! Admission for every session launch. Starting entries in the registry are
//! reservations. Transition to a final state releases them without a second ledger.
pub(crate) mod host;
mod measurements;
mod roles;
mod survey;
use crate::store::attempts::Process;
pub(crate) use measurements::{Cache, MAX_AGE, Report};
use poimen_domain::session::{SessionId, State};
use poimen_sdk::{AdmissionRequest, ResourceRole};
pub(crate) use roles::RoleCache;
use std::path::PathBuf;
pub(crate) use survey::survey;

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
