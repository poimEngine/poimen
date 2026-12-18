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
    pub rss_bytes: u64,
    /// Authoritative cgroup v2 `memory.current` bytes when delegated cgroups are active.
    pub cgroup_memory_bytes: Option<u64>,
    /// In-memory VT scrollback / ring buffer bytes held by the holder.
    pub scrollback_bytes: u64,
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
            rss_bytes: status.rss_bytes.unwrap_or(0),
            cgroup_memory_bytes: status.cgroup_memory_bytes,
            scrollback_bytes: status.scrollback_bytes.unwrap_or(0),
            descendant_count: status.descendant_count.unwrap_or(0),
            idle_secs,
        }
    }

    /// Effective attributed memory in bytes (preferring authoritative cgroup accounting when available).
    pub fn effective_memory_bytes(&self) -> u64 {
        self.cgroup_memory_bytes.unwrap_or(self.rss_bytes)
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

/// Request to admit a new session or agent turn under the resource governor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionRequest {
    pub role: ResourceRole,
    pub estimated_bytes: u64,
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

/// Public extension trait for resource admission, memory reclamation, and cleanup accounting.
pub trait ResourceGovernor: Send + Sync {
    fn name(&self) -> &'static str;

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
/// Enforces a simple session count cap without aggressive reclamation; advanced RAM policies live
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

    fn admit(
        &self,
        _req: &AdmissionRequest,
        _host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> AdmissionDecision {
        if sessions.len() >= self.max_concurrent {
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
