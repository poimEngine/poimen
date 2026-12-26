//! Destination-side pull controller for delegated node assignments (P16a, #161, A10/A15/A32/A33).
//!
//! Destination B lists and watches ONLY `Assignment` resources targeted at B from an origin A
//! using [`UnifiedProjection`] (`#160`). Before deciding whether an offer is ready to claim, B
//! re-reads the authoritative `Assignment` document from A (`GetResource`), verifies that
//! `spec.target == B` and `status.phase == "offered"`, checks the local quota offered to A
//! (`Store::peer_quota`, `#159`) and local available memory (`LocalCapacity`), and persists a
//! durable [`PullWait`] whenever quota or capacity is insufficient. No process is started here.
use crate::projections::{Error, PeerSource, Scope, SyncReport, UnifiedProjection};
use crate::store::Store;
use crate::store::assignments::{ASSIGNMENT_KIND, AssignmentPhase, PullWait, parse_assignment};
use poimen_domain::resource::Resource;
use poimen_protocol::v2::{Operation, Reply};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Local capacity snapshot evaluated on destination B before claiming an offered assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalCapacity {
    /// Available local memory in bytes, or `None` when memory cannot be reliably measured (A22).
    pub available_bytes: Option<u64>,
    /// Active delegated sessions currently running on B for this origin.
    pub active_sessions_for_origin: u32,
    /// Memory bytes currently consumed or reserved on B for this origin's delegated work.
    pub used_bytes_for_origin: u64,
}

/// Reason a destination machine waits before claiming an offered assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    /// No capacity quota is offered to this origin (the default zero quota from P15a/#159).
    ZeroQuota,
    /// Origin has already reached its offered `max_sessions` limit on this machine.
    QuotaSessions { active: u32, max: u32 },
    /// Adding this assignment would exceed the memory quota offered to this origin.
    QuotaMemory {
        requested_bytes: u64,
        quota_remaining_bytes: u64,
    },
    /// Local host/cgroup memory cannot be reliably measured right now (A22 pause rule).
    CapacityUnknown,
    /// Local available host/cgroup memory is smaller than the assignment's memory request.
    CapacityMemory {
        requested_bytes: u64,
        available_bytes: u64,
    },
}

impl WaitReason {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ZeroQuota => "zero_quota",
            Self::QuotaSessions { .. } => "quota_sessions_wait",
            Self::QuotaMemory { .. } => "quota_memory_wait",
            Self::CapacityUnknown => "capacity_unknown",
            Self::CapacityMemory { .. } => "capacity_wait",
        }
    }
}

/// Why an authoritative `Assignment` was rejected on destination B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRejection {
    /// Document is not a valid `Assignment` owned by the expected origin.
    InvalidAssignment,
    /// `spec.target` names a different machine than this destination.
    WrongTarget,
}

/// Validated candidate ready for the `claim` step (P18, #163).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimCandidate {
    pub origin: String,
    pub assignment_uid: Uuid,
    pub run_uid: Uuid,
    pub node_uid: Uuid,
    pub expected_version: u64,
    pub generation: u64,
    pub memory_bytes: u64,
    pub cpu_millis: u32,
}

/// Result of re-reading and locally evaluating one `Assignment` on destination B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullDecision {
    /// Offer is valid, targeted at this machine, and fits both offered quota and local capacity.
    ReadyToClaim(ClaimCandidate),
    /// Offer is valid and targeted at this machine, but local quota or capacity requires waiting.
    /// A durable `pull_waits` record has been persisted in B's store.
    Wait(WaitReason),
    /// Authoritative assignment is no longer in `offered` phase (or is being deleted).
    NotOffered { phase: String },
    /// Authoritative assignment no longer exists or is no longer visible.
    Gone,
    /// Offer violates origin ownership, schema, or target machine binding.
    Rejected(PullRejection),
}

/// Origin selector parameters for one pull reconciliation pass on destination B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullOrigin<'a> {
    pub origin: &'a str,
    pub workspace: &'a str,
    pub permission_epoch: u64,
    pub max_steps: usize,
}

/// Summary of one full reconcile pass for an origin on destination B.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PullReconcileReport {
    pub sync: SyncReport,
    pub decisions: Vec<(Uuid, PullDecision)>,
}

/// Destination-side pull controller. Tracks only `Assignment` resources targeted at
/// `local_machine` across one or more origins.
pub struct PullController {
    local_machine: String,
    projection: UnifiedProjection,
}

impl PullController {
    pub fn new(local_machine: impl Into<String>) -> Self {
        Self {
            local_machine: local_machine.into(),
            projection: UnifiedProjection::new(),
        }
    }

    pub fn local_machine(&self) -> &str {
        &self.local_machine
    }

    pub fn projection(&self) -> &UnifiedProjection {
        &self.projection
    }

    /// Build the exact `Scope` B uses to List and Watch ONLY its own assignments on `origin`.
    pub fn scope(&self, origin: &str, workspace: &str, permission_epoch: u64) -> Scope {
        Scope {
            origin: origin.to_owned(),
            principal: self.local_machine.clone(),
            permission_epoch,
            workspace: workspace.to_owned(),
            kind: Some(ASSIGNMENT_KIND.to_owned()),
            target: Some(self.local_machine.clone()),
            phase: None,
            threads: false,
        }
    }

    /// Re-read the authoritative `Assignment` document (`GetResource`) from `origin`, validate its
    /// target and phase, evaluate B's offered quota (`#159`) and local capacity, and persist or
    /// clear B's durable `pull_waits` entry.
    pub fn evaluate_resource(
        &self,
        origin: &str,
        assignment_uid: Uuid,
        authoritative: Option<&Resource>,
        store: &Store,
        capacity: LocalCapacity,
    ) -> Result<PullDecision, Error> {
        let Some(resource) = authoritative else {
            store
                .clear_pull_wait(origin, assignment_uid)
                .map_err(|_| Error::Storage)?;
            return Ok(PullDecision::Gone);
        };
        if resource.uid != assignment_uid || resource.owner_machine != origin {
            return Ok(PullDecision::Rejected(PullRejection::InvalidAssignment));
        }
        let Ok(spec) = parse_assignment(resource) else {
            return Ok(PullDecision::Rejected(PullRejection::InvalidAssignment));
        };
        if spec.target != self.local_machine {
            return Ok(PullDecision::Rejected(PullRejection::WrongTarget));
        }
        if resource.deletion_timestamp.is_some()
            || resource.status.phase != AssignmentPhase::Offered.as_str()
        {
            store
                .clear_pull_wait(origin, assignment_uid)
                .map_err(|_| Error::Storage)?;
            return Ok(PullDecision::NotOffered {
                phase: resource.status.phase.clone(),
            });
        }

        let wait_reason = match store.peer_quota(origin).map_err(|_| Error::Storage)? {
            None => Some(WaitReason::ZeroQuota),
            Some(quota) if capacity.active_sessions_for_origin >= quota.max_sessions => {
                Some(WaitReason::QuotaSessions {
                    active: capacity.active_sessions_for_origin,
                    max: quota.max_sessions,
                })
            }
            Some(quota) => {
                let quota_bytes = quota.memory_mib.saturating_mul(1024 * 1024);
                let remaining = quota_bytes.saturating_sub(capacity.used_bytes_for_origin);
                if spec.memory_bytes > remaining {
                    Some(WaitReason::QuotaMemory {
                        requested_bytes: spec.memory_bytes,
                        quota_remaining_bytes: remaining,
                    })
                } else {
                    match capacity.available_bytes {
                        None => Some(WaitReason::CapacityUnknown),
                        Some(available_bytes) if available_bytes < spec.memory_bytes => {
                            Some(WaitReason::CapacityMemory {
                                requested_bytes: spec.memory_bytes,
                                available_bytes,
                            })
                        }
                        Some(_) => None,
                    }
                }
            }
        };

        if let Some(reason) = wait_reason {
            let wait = PullWait {
                origin: origin.to_owned(),
                assignment_uid,
                observed_version: resource.resource_version,
                memory_bytes: spec.memory_bytes,
                reason: reason.code().to_owned(),
                updated_at_ms: now_ms(),
            };
            store.record_pull_wait(&wait).map_err(|_| Error::Storage)?;
            return Ok(PullDecision::Wait(reason));
        }

        store
            .clear_pull_wait(origin, assignment_uid)
            .map_err(|_| Error::Storage)?;
        Ok(PullDecision::ReadyToClaim(ClaimCandidate {
            origin: origin.to_owned(),
            assignment_uid,
            run_uid: spec.run_uid,
            node_uid: spec.node_uid,
            expected_version: resource.resource_version,
            generation: resource.generation,
            memory_bytes: spec.memory_bytes,
            cpu_millis: spec.cpu_millis,
        }))
    }

    /// Synchronize `Assignment` resources targeted at `self.local_machine` from `origin` via
    /// List + Watch (recovering transparently from `cursor_expired` / log compaction), then
    /// re-read each discovered offer authoritatively (`GetResource`) and evaluate local quota and
    /// capacity on destination B.
    ///
    /// On `Error::Forbidden` (revoked read grant), purges `origin` from the projection and clears
    /// any stored `pull_waits` for `origin`.
    pub fn reconcile_origin<F>(
        &mut self,
        target: PullOrigin<'_>,
        mut rpc: F,
        store: &Store,
        capacity: LocalCapacity,
    ) -> Result<PullReconcileReport, Error>
    where
        F: FnMut(Operation) -> Reply,
    {
        let PullOrigin {
            origin,
            workspace,
            permission_epoch,
            max_steps,
        } = target;
        let scope = self.scope(origin, workspace, permission_epoch);
        let sync = {
            let mut source = PeerSource::new(&mut rpc);
            match self.projection.sync_origin(&mut source, &scope, max_steps) {
                Ok(report) => report,
                Err(Error::Forbidden) => {
                    let _ = store.clear_pull_waits_for_origin(origin);
                    return Err(Error::Forbidden);
                }
                Err(err) => return Err(err),
            }
        };

        let mut visible_uids = BTreeSet::new();
        for (key, res) in self.projection.snapshot() {
            if key.origin == origin && res.kind == ASSIGNMENT_KIND {
                visible_uids.insert(res.uid);
            }
        }

        // Remove stale pull waits for offers that left the projection.
        for wait in store.pull_waits(Some(origin)).map_err(|_| Error::Storage)? {
            if !visible_uids.contains(&wait.assignment_uid) {
                store
                    .clear_pull_wait(origin, wait.assignment_uid)
                    .map_err(|_| Error::Storage)?;
            }
        }

        let mut decisions = Vec::with_capacity(visible_uids.len());
        for uid in visible_uids {
            let reply = rpc(Operation::GetResource {
                workspace: workspace.to_owned(),
                uid,
            });
            let authoritative = match reply {
                Reply::Resource { resource } => Some(resource),
                Reply::Error { code, .. } if code == "not_found" => None,
                Reply::Error { code, .. } if code == "forbidden" => {
                    self.projection.purge_origin(origin);
                    let _ = store.clear_pull_waits_for_origin(origin);
                    return Err(Error::Forbidden);
                }
                Reply::Error { .. } => return Err(Error::Storage),
                _ => return Err(Error::InvalidDocument),
            };
            let decision =
                self.evaluate_resource(origin, uid, authoritative.as_ref(), store, capacity)?;
            decisions.push((uid, decision));
        }

        Ok(PullReconcileReport { sync, decisions })
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "pull_tests.rs"]
mod tests;
