//! Public `ResourceGovernor` trait and resource accounting types (#59).
//!
//! The public core ships `CommunityGovernor`. External or private crates (such as `poimen-lowmem`)
//! implement `ResourceGovernor` against these public types without the core depending on them.

use poimen_domain::session::SessionId;
use poimen_protocol::holder::{HolderCleanupCapability, HolderStatus};

/// Operational role of a session used by resource governors to prioritize memory protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceRole {
    /// Coordinating lead agent; highest priority, never evicted automatically.
    Lead,
    /// Interactive or active worker session currently running or holding unsaved changes.
    Active,
    /// Background worker agent that can be queued or have scrollback compacted.
    Worker,
    /// Idle session with no active foreground work.
    Idle,
}

/// Honest capability level of process-tree cleanup on the current host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupCapability {
    /// Linux delegated per-user cgroup v2 scope: authoritative process-tree accounting and cleanup.
    CgroupV2Delegated,
    /// Fallback session/process-group cleanup when delegated cgroup v2 is unavailable.
    ProcessGroupLimited { reason: String },
}

impl From<HolderCleanupCapability> for CleanupCapability {
    fn from(cap: HolderCleanupCapability) -> Self {
        match cap {
            HolderCleanupCapability::CgroupV2Delegated => Self::CgroupV2Delegated,
            HolderCleanupCapability::ProcessGroupLimited { reason } => {
                Self::ProcessGroupLimited { reason }
            }
        }
    }
}

/// Point-in-time resource observation for one managed session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionResourceSnapshot {
    pub session: SessionId,
    pub role: ResourceRole,
    pub has_unsaved_work: bool,
    /// Resident set size summed across attributable processes in this session.
    pub rss_bytes: Option<u64>,
    /// Total reservation for this session, including its already observed consumption.
    pub reservation_bytes: u64,
    /// Authoritative cgroup v2 `memory.current` bytes when delegated cgroups are active.
    pub cgroup_memory_bytes: Option<u64>,
    /// In-memory VT scrollback / ring buffer bytes held by the holder.
    pub scrollback_bytes: Option<u64>,
    /// Number of attributable live descendant processes (including subshells, test runners, etc.).
    pub descendant_count: u32,
    /// Seconds since last input/output activity on this session.
    pub idle_secs: u64,
}

impl SessionResourceSnapshot {
    /// Build a resource snapshot from a live `HolderStatus` response.
    pub fn from_holder_status(
        session: SessionId,
        role: ResourceRole,
        has_unsaved_work: bool,
        idle_secs: u64,
        status: &HolderStatus,
    ) -> Self {
        Self {
            session,
            role,
            has_unsaved_work,
            rss_bytes: status.rss_bytes,
            reservation_bytes: 0,
            cgroup_memory_bytes: status.cgroup_memory_bytes,
            scrollback_bytes: status.scrollback_bytes,
            descendant_count: status.descendant_count.unwrap_or(0),
            idle_secs,
        }
    }

    /// Effective attributed memory in bytes (preferring authoritative cgroup accounting when available).
    pub fn effective_memory_bytes(&self) -> Option<u64> {
        self.cgroup_memory_bytes.or(self.rss_bytes)
    }

    /// Charge the larger of measured usage and the reservation, never both.
    /// A pending launch can have a reservation before it has any processes.
    pub fn committed_bytes(&self) -> Option<u64> {
        match self.effective_memory_bytes() {
            Some(used) => Some(used.max(self.reservation_bytes)),
            None if self.reservation_bytes > 0 => Some(self.reservation_bytes),
            None => None,
        }
    }
}

/// Host memory capacity and configured Poimen RAM budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemorySnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
    /// Configured target RAM budget for all Poimen-managed sessions combined.
    pub budget_bytes: u64,
}

/// The local mechanism selected by the host for an admitted launch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkloadClass {
    #[default]
    Unknown,
    Pty,
    IdleAdapter,
    RemoteApiStream,
    ToolWorker,
}

/// Request to admit a new session or agent turn under the resource governor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionRequest {
    pub role: ResourceRole,
    pub estimated_bytes: u64,
}

impl AdmissionRequest {
    /// Size the ticket with the installed governor while retaining its trusted role and any measured demand.
    pub fn for_workload(
        mut self,
        policy: &dyn ResourceGovernor,
        class: WorkloadClass,
        local_peak: Option<u64>,
    ) -> Self {
        self.estimated_bytes = policy
            .estimate_local_bytes(class, self.estimated_bytes)
            .max(local_peak.unwrap_or(0));
        self
    }

    /// Minimum free memory after the launch. The daemon enforces these floors
    /// even if a custom governor would otherwise accept the request.
    pub fn headroom_bytes(&self) -> u64 {
        (if self.role == ResourceRole::Lead {
            128
        } else {
            256
        }) << 20
    }

    fn ceiling(&self, budget: u64) -> u64 {
        if self.role == ResourceRole::Lead {
            budget
        } else {
            // Reserve at least 15% for coordination, rounding down to bytes.
            ((budget as u128 * 85) / 100) as u64
        }
    }

    /// Enforce every known constraint even when a first terminal is the only
    /// permitted operation. Unknown values never become spare bytes.
    pub fn first_capacity_error(
        &self,
        budget: Option<u64>,
        available: Option<u64>,
    ) -> Option<&'static str> {
        if budget.is_some_and(|bytes| self.estimated_bytes > self.ceiling(bytes)) {
            return Some("budget");
        }
        if available.is_some_and(|bytes| {
            self.estimated_bytes
                .checked_add(self.headroom_bytes())
                .is_none_or(|needed| needed > bytes)
        }) {
            return Some("host headroom");
        }
        None
    }

    /// Available memory is already net of outstanding reservations.
    pub fn capacity_error(
        &self,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> Option<&'static str> {
        if host.budget_bytes == 0 || host.total_bytes == 0 {
            return Some("missing budget");
        }
        let Some(projected) = sessions.iter().try_fold(self.estimated_bytes, |sum, s| {
            sum.checked_add(s.committed_bytes()?)
        }) else {
            return Some("memory unknown");
        };
        if projected > self.ceiling(host.budget_bytes) {
            return Some("budget");
        }
        if self
            .estimated_bytes
            .checked_add(self.headroom_bytes())
            .is_none_or(|needed| needed > host.available_bytes)
        {
            return Some("host headroom");
        }
        None
    }
}

/// Decision returned by `ResourceGovernor::admit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    /// Work is deferred into a capacity queue (e.g. `"queued: resource_capacity"`) until capacity frees.
    Queue {
        reason: String,
    },
    Deny {
        reason: String,
    },
}

/// Concrete, verifiable memory-reclamation action planned by a `ResourceGovernor`.
///
/// Note: suspending a process (`SIGSTOP`) is intentionally absent because freezing execution does
/// not return RAM to the OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReclaimAction {
    /// Trim or compact in-memory scrollback down to `target_bytes`.
    CompactScrollback {
        session: SessionId,
        target_bytes: u64,
        reason: String,
    },
    /// Persist inactive VT scrollback to private `0600` disk storage and free the RAM buffer.
    SpillScrollbackToDisk { session: SessionId, reason: String },
    /// Gracefully terminate a low-priority idle session with no unsaved work.
    EvictIdle { session: SessionId, reason: String },
}

/// Outcome reported after cleaning up a terminated session's process scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    pub session: SessionId,
    pub capability: CleanupCapability,
    pub reaped_pids: Vec<u32>,
    pub surviving_pids: Vec<u32>,
    pub reclaimed_bytes: u64,
    pub note: Option<String>,
}

/// A live request on one host. The destination assigns the ticket, role and cost.
#[derive(Debug, Clone)]
pub struct CapacityRequest {
    /// Arrival order within the current queue. Valid only for this selection.
    pub ticket: u64,
    pub queued_at_ms: u64,
    pub request: AdmissionRequest,
    /// Eligibility checked by the host. Selection never grants permission.
    pub authorized: bool,
}

/// Optional ordering advice. All times use the same host monotonic clock.
pub trait AdmissionQueue {
    /// Return one live ticket or defer everyone. The daemon rechecks the caller,
    /// memory floors and regular admission before committing a reservation.
    fn select_waiting(
        &self,
        queue: &[CapacityRequest],
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
        sampled_at_ms: u64,
        now_ms: u64,
    ) -> Option<u64>;
}

/// Public extension trait for resource admission, memory reclamation, and cleanup accounting.
pub trait ResourceGovernor: Send + Sync {
    /// Incremental local bytes. Existing governors retain the original role-based estimate.
    fn estimate_local_bytes(&self, _class: WorkloadClass, role_estimate: u64) -> u64 {
        role_estimate
    }

    /// Existing governors keep FIFO, including when telemetry is incomplete.
    fn admission_queue(&self) -> Option<&dyn AdmissionQueue> {
        None
    }

    /// Opt-in advice about finite validation work. A default implementation
    /// keeps existing external governors source-compatible.
    fn adaptive_validation(&self, _memory: crate::ValidationHeadroom) -> crate::ValidationPlan {
        crate::ValidationPlan::strict(crate::ValidationReason::CommunityFallback)
    }

    fn name(&self) -> &'static str;

    /// Opt in to the daemon's periodic, one-action pressure controller.
    fn live_reclaim(&self) -> bool {
        false
    }

    /// Only measured usage, including the daemon and holders, drives recovery.
    fn plan_live_reclaim(
        &self,
        _host: &HostMemorySnapshot,
        _sessions: &[SessionResourceSnapshot],
        _infrastructure_bytes: u64,
    ) -> Option<ReclaimAction> {
        None
    }

    /// The composed holder uses the same governor factory as the daemon.
    /// Create files lazily so an unavailable disk cannot prevent PTY startup.
    fn history_store(
        &self,
        _root: &std::path::Path,
        _session: SessionId,
    ) -> Option<Box<dyn crate::history::HistoryStore>> {
        None
    }

    /// Optional fallback for the first local terminal only. The daemon
    /// checks that there are no other reservations and enforces known limits.
    /// Existing policies opt out until they explicitly accept incomplete data.
    fn admit_unmeasured(
        &self,
        _request: &AdmissionRequest,
        _budget: Option<u64>,
        _available: Option<u64>,
    ) -> AdmissionDecision {
        AdmissionDecision::Queue {
            reason: "queued: resource_capacity (memory unknown)".into(),
        }
    }

    fn admit(
        &self,
        req: &AdmissionRequest,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> AdmissionDecision;

    fn plan_reclaim(
        &self,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> Vec<ReclaimAction>;

    fn record_cleanup(&self, report: &CleanupReport);
}

/// Default open-source community governor shipped in `poimEngine/poimen`.
///
/// Enforces a session count cap and minimum memory margins without aggressive reclamation; advanced RAM policies live
/// in external implementations such as `poimen-lowmem`.
#[derive(Debug, Clone)]
pub struct CommunityGovernor {
    pub max_concurrent: usize,
}

impl Default for CommunityGovernor {
    fn default() -> Self {
        Self { max_concurrent: 32 }
    }
}

impl ResourceGovernor for CommunityGovernor {
    fn name(&self) -> &'static str {
        "community"
    }

    fn admit_unmeasured(
        &self,
        req: &AdmissionRequest,
        budget: Option<u64>,
        available: Option<u64>,
    ) -> AdmissionDecision {
        if self.max_concurrent > 0 && req.first_capacity_error(budget, available).is_none() {
            AdmissionDecision::Allow
        } else {
            AdmissionDecision::Queue {
                reason: "queued: resource_capacity (first terminal)".into(),
            }
        }
    }

    fn admit(
        &self,
        req: &AdmissionRequest,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> AdmissionDecision {
        if let Some(detail) = req.capacity_error(host, sessions) {
            AdmissionDecision::Queue {
                reason: format!("queued: resource_capacity ({detail})"),
            }
        } else if sessions.len() >= self.max_concurrent {
            AdmissionDecision::Queue {
                reason: format!(
                    "queued: resource_capacity (max_concurrent={})",
                    self.max_concurrent
                ),
            }
        } else {
            AdmissionDecision::Allow
        }
    }

    fn plan_reclaim(
        &self,
        _host: &HostMemorySnapshot,
        _sessions: &[SessionResourceSnapshot],
    ) -> Vec<ReclaimAction> {
        Vec::new()
    }

    fn record_cleanup(&self, _report: &CleanupReport) {}
}
