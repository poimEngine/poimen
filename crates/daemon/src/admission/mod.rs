//! Admission for every session launch. Starting entries in the registry are
//! reservations. Transition to a final state releases them without a second ledger.
pub(crate) mod host;
use crate::holder_client::query_for_admission;
use poimen_config::RoleResourceTier;
use poimen_domain::session::SessionId;
use poimen_sdk::{
    AdmissionDecision, AdmissionRequest, ResourceGovernor, ResourceRole, SessionResourceSnapshot,
};
use std::path::PathBuf;

pub(crate) struct Candidate {
    pub id: SessionId,
    pub reservation: AdmissionRequest,
    pub holder: Option<(PathBuf, u32, u32)>,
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

fn wait(detail: &str) -> AdmissionDecision {
    AdmissionDecision::Queue {
        reason: format!("queued: resource_capacity ({detail})"),
    }
}

pub(crate) fn decide(
    governor: &dyn ResourceGovernor,
    req: &AdmissionRequest,
    candidates: Vec<Candidate>,
) -> AdmissionDecision {
    let mut sessions = Vec::with_capacity(candidates.len());
    let mut pending = 0u64;
    let mut infrastructure = vec![std::process::id()];
    for Candidate {
        id,
        reservation,
        holder,
    } in candidates
    {
        let role = reservation.role;
        let reserved = reservation.estimated_bytes;
        if let Some((dir, pid, child)) = holder {
            let Ok(status) = query_for_admission(&dir, id) else {
                return wait("holder unavailable");
            };
            if status.child_pid != child {
                return wait("holder identity changed");
            }
            if status.exit.is_some() {
                continue;
            }
            if status
                .history
                .as_ref()
                .is_some_and(|h| h.last_error.is_some())
            {
                return wait("history recovery pending");
            }
            let mut observed =
                SessionResourceSnapshot::from_holder_status(id, role, true, 0, &status);
            let Some(used) = observed.effective_memory_bytes() else {
                return wait("memory unknown");
            };
            observed.reservation_bytes = reserved;
            pending = pending.saturating_add(reserved.saturating_sub(used));
            infrastructure.push(pid);
            sessions.push(observed);
        } else {
            pending = pending.saturating_add(reserved);
            sessions.push(SessionResourceSnapshot {
                session: id,
                role,
                has_unsaved_work: true,
                rss_bytes: None,
                reservation_bytes: reserved,
                cgroup_memory_bytes: None,
                scrollback_bytes: None,
                descendant_count: 0,
                idle_secs: 0,
            });
        }
    }
    let Some(mut host) = host::measure() else {
        return wait("host memory unknown");
    };
    // The host's available measurement already reflects observed usage.
    // Charge only the outstanding fraction of each reservation against it.
    host.available_bytes = host.available_bytes.saturating_sub(pending);
    // Holder RSS includes the screen and scrollback, not the PTY child tree.
    for pid in infrastructure {
        let Some(bytes) = host::rss(pid) else {
            return wait("infrastructure memory unknown");
        };
        host.budget_bytes = host.budget_bytes.saturating_sub(bytes);
    }
    let decision = governor.admit(req, &host, &sessions);
    if decision == AdmissionDecision::Allow
        && let Some(reason) = req.capacity_error(&host, &sessions)
    {
        return wait(reason);
    }
    decision
}
