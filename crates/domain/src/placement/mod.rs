//! Deterministic machine placement proposal and target revalidation (A10, A22, A23 · P22 / #168).
//!
//! Pure domain logic: zero I/O, zero clocks, zero floating point. Identical snapshots always yield
//! the exact same proposal, exclusions, tie-break explanation, and data transfer summary.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Maximum telemetry sample age allowed for placement eligibility (A23 §1: 30 s).
pub const MAX_TELEMETRY_AGE_SECS: u64 = 30;

/// Percentage of managed budget available to non-Lead (`Worker`) workloads (A22 / A23 §2: 85%).
pub const WORKER_BUDGET_SHARE_PCT: u64 = 85;

/// Minimum host available memory kept free after admitting a non-Lead workload (A22: 256 MiB).
pub const WORKER_HOST_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;

/// Minimum host available memory kept free after admitting a Lead workload (A22: 128 MiB).
pub const LEAD_HOST_HEADROOM_BYTES: u64 = 128 * 1024 * 1024;

/// Workload role class controlling budget share and host headroom floors (A22 / A23 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementRole {
    /// Coordinating lead session (uses full budget and 128 MiB host floor).
    Lead,
    /// Ordinary worker or delegated task (uses 85% of budget and 256 MiB host floor).
    #[default]
    Worker,
}

/// Summary of input files/data that would be transferred if the task runs on a remote machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TransferSummary {
    pub files: u32,
    pub bytes: u64,
    /// Whether the manifest passed structural validation (relative paths, no symlinks, etc.).
    pub manifest_valid: bool,
    /// Whether secret/credential detection flagged sensitive inputs.
    pub contains_secrets: bool,
}

impl TransferSummary {
    pub fn empty_valid() -> Self {
        Self {
            files: 0,
            bytes: 0,
            manifest_valid: true,
            contains_secrets: false,
        }
    }
}

/// Resource demand and mandatory constraints for placing one node (A23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementDemand {
    /// Required memory in bytes.
    pub memory_bytes: u64,
    /// Optional mandatory CPU requirement in millicores (e.g. `2000` for 2 vCPUs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u32>,
    /// Optional mandatory disk space requirement in bytes (in addition to `transfer.bytes` on remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    /// Whether a GPU is mandatory.
    #[serde(default)]
    pub gpu_required: bool,
    /// Optional mandatory provider name (e.g. `"claude"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Role class controlling budget share (`85%` for `Worker`) and host headroom (`256`/`128` MiB).
    #[serde(default)]
    pub role: PlacementRole,
    /// Data that will move if the task is placed on a remote machine (`0` bytes when kept local).
    #[serde(default = "TransferSummary::empty_valid")]
    pub transfer: TransferSummary,
    /// Optional mandatory maximum cost in cents (A23 §4: unknown cost never satisfies a cap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_cents: Option<u64>,
    /// Optional maximum acceptable round-trip latency in ms for remote machines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rtt_ms: Option<u64>,
}

/// Snapshot of one candidate machine (local or remote) used by [`propose_machine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMachine {
    /// Stable unique identifier (used as final deterministic tie-breaker).
    pub machine_id: String,
    /// `true` for the local host, `false` for a remote mesh peer.
    pub is_local: bool,
    /// Whether the machine is currently reachable/online.
    pub online: bool,
    /// Whether execution is authorized on this machine (local is `true`; remote needs explicit permission).
    pub execution_authorized: bool,
    /// Age of the latest telemetry sample in seconds (`None` means never sampled / unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age_secs: Option<u64>,
    /// Free remote memory quota `Q` in bytes (`None` or `0` on a remote host fails with `ZeroQuota`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_memory_free_bytes: Option<u64>,
    /// Maximum remote sessions authorized by quota (`None` or `0` on a remote host fails `ZeroQuota`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_max_sessions: Option<u32>,
    /// Active sessions currently running on the candidate (used for concurrency check and tie-break).
    pub active_sessions: u32,
    /// Configured managed RAM budget on the candidate (`None` = unknown, excluded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_bytes: Option<u64>,
    /// Managed RAM usage plus reservations currently charged against the candidate's budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_used_bytes: Option<u64>,
    /// Host available memory reported by the candidate (`None` = unknown, never treated as zero).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_available_bytes: Option<u64>,
    /// Unconsumed reservations on the host subtracted from host available memory `H`.
    #[serde(default)]
    pub unconsumed_reservations_bytes: u64,
    /// Available CPU in millicores (`None` = unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_available_millis: Option<u32>,
    /// Available disk space in bytes (`None` = unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_available_bytes: Option<u64>,
    /// Whether a usable GPU is present (`None` = unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_available: Option<bool>,
    /// Providers available on the candidate (e.g. `["claude", "simulator"]`).
    #[serde(default)]
    pub available_providers: Vec<String>,
    /// Estimated task cost in cents on this candidate (`None` = unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_cents: Option<u64>,
    /// Measured RTT in ms (for remote peers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    /// Whether the candidate can meet the task deadline.
    pub deadline_feasible: bool,
}

/// Machine-readable reason why a candidate was excluded by hard filters or insufficient margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionCode {
    Offline,
    Unauthorized,
    ZeroQuota,
    InvalidManifest,
    SecretsInTransfer,
    DeadlineExceeded,
    MissingTelemetry,
    StaleTelemetry,
    MissingMemoryMetric,
    MissingCpuMetric,
    InsufficientCpu,
    MissingGpuMetric,
    InsufficientGpu,
    MissingDiskMetric,
    InsufficientDisk,
    ProviderUnavailable,
    ConcurrencyLimit,
    CostUnknown,
    CostExceeded,
    InsufficientMargin,
}

/// Which memory ceiling (`Q`, `P`, or `H`) constrained the candidate's effective free memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginBottleneck {
    /// Remote authorized quota `Q`.
    Quota,
    /// Managed budget share `P`.
    Budget,
    /// Host available memory minus A22 headroom and unconsumed reservations `H`.
    Host,
}

/// Deterministic tie-break step that selected the winning machine (A23 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TieBreakReason {
    /// Only one eligible machine remained after hard filters.
    OnlyCandidate,
    /// Strictly higher post-demand memory margin `margin_bytes`.
    HigherMargin,
    /// Margins tied; chosen for fewer `active_sessions`.
    FewerSessions,
    /// Margins and `active_sessions` tied; chosen by lexicographically smallest `machine_id`.
    StableId,
}

/// Evaluated score of one eligible candidate machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateScore {
    pub machine_id: String,
    pub is_local: bool,
    /// Remaining memory margin in bytes after subtracting `demand.memory_bytes` (`>= 0`).
    pub margin_bytes: u64,
    /// Effective free memory before subtracting demand (`min(Q, P, H)` remote or `min(P, H)` local).
    pub effective_free_bytes: u64,
    pub active_sessions: u32,
    /// Free remote quota `Q` (`None` when local).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q_free_bytes: Option<u64>,
    /// Managed budget free capacity `P`.
    pub p_free_bytes: u64,
    /// Host available memory minus A22 headroom and unconsumed reservations `H`.
    pub h_free_bytes: u64,
    pub bottleneck: MarginBottleneck,
    /// Input bytes that will be transferred if this candidate is selected (`0` if local).
    pub transfer_bytes: u64,
}

/// Detailed explanation of why one candidate was discarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedCandidate {
    pub machine_id: String,
    pub is_local: bool,
    pub code: ExclusionCode,
    pub reason: String,
    /// `true` when the caller should request fresh telemetry from this machine (A23 example C).
    pub refresh_telemetry: bool,
    /// `true` when historical telemetry was kept marked as stale instead of overwritten/zeroed.
    pub stale_telemetry_retained: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_available_bytes: Option<u64>,
}

/// Summary of the data that will be transferred for the proposed placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferPlan {
    pub will_transfer: bool,
    pub bytes: u64,
    pub files: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// Complete deterministic placement proposal (A10 / A23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<CandidateScore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tie_break: Option<TieBreakReason>,
    pub tie_break_detail: String,
    /// All eligible candidates ordered deterministically (winner first).
    pub candidates: Vec<CandidateScore>,
    /// All discarded candidates ordered by `machine_id` with explicit reasons.
    pub excluded: Vec<ExcludedCandidate>,
    pub data_to_move: TransferPlan,
    /// Manual confirmation is required by default (A23 §4).
    pub requires_confirmation: bool,
    /// Poimen delegates new work and never migrates live processes (A23).
    pub never_migrates_live_processes: bool,
}

/// Result of revalidating a placement right before reserving capacity on target machine B (A23 §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RevalidationOutcome {
    /// Target still fits under current local measurements and quota; safe to reserve.
    Admitted { score: CandidateScore },
    /// Telemetry aged or capacity/quota dropped between proposal and reservation: queue without launching.
    CapacityWait {
        code: ExclusionCode,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deficit_bytes: Option<u64>,
    },
    /// Hard policy/authorization/manifest failure: refuse without queuing.
    Rejected { code: ExclusionCode, reason: String },
}

fn exclude(
    c: &CandidateMachine,
    code: ExclusionCode,
    reason: impl Into<String>,
    refresh_telemetry: bool,
    stale_telemetry_retained: bool,
) -> ExcludedCandidate {
    ExcludedCandidate {
        machine_id: c.machine_id.clone(),
        is_local: c.is_local,
        code,
        reason: reason.into(),
        refresh_telemetry,
        stale_telemetry_retained,
        sample_age_secs: c.sample_age_secs,
        retained_available_bytes: stale_telemetry_retained
            .then_some(c.host_available_bytes)
            .flatten(),
    }
}

fn compute_p(role: PlacementRole, budget_bytes: u64, managed_used_bytes: u64) -> u64 {
    let share = match role {
        PlacementRole::Lead => budget_bytes,
        PlacementRole::Worker => budget_bytes
            .saturating_mul(WORKER_BUDGET_SHARE_PCT)
            .saturating_div(100),
    };
    share.saturating_sub(managed_used_bytes)
}

fn compute_h(
    role: PlacementRole,
    host_available_bytes: u64,
    unconsumed_reservations_bytes: u64,
) -> u64 {
    let headroom = match role {
        PlacementRole::Lead => LEAD_HOST_HEADROOM_BYTES,
        PlacementRole::Worker => WORKER_HOST_HEADROOM_BYTES,
    };
    host_available_bytes
        .saturating_sub(headroom)
        .saturating_sub(unconsumed_reservations_bytes)
}

fn effective_free(q: Option<u64>, p: u64, h: u64) -> (u64, MarginBottleneck) {
    let (mut best, mut bottleneck) = if p <= h {
        (p, MarginBottleneck::Budget)
    } else {
        (h, MarginBottleneck::Host)
    };
    if let Some(q_val) = q
        && q_val <= best
    {
        best = q_val;
        bottleneck = MarginBottleneck::Quota;
    }
    (best, bottleneck)
}

fn evaluate_candidate(
    demand: &PlacementDemand,
    c: &CandidateMachine,
) -> Result<CandidateScore, ExcludedCandidate> {
    if !c.online {
        return Err(exclude(
            c,
            ExclusionCode::Offline,
            "machine is offline or unreachable",
            false,
            false,
        ));
    }
    if !c.execution_authorized {
        return Err(exclude(
            c,
            ExclusionCode::Unauthorized,
            "remote execution is not authorized for this machine",
            false,
            false,
        ));
    }

    // Remote-specific authorization, quota, manifest, and secret transfer checks.
    let q_free = if c.is_local {
        None
    } else {
        if !demand.transfer.manifest_valid {
            return Err(exclude(
                c,
                ExclusionCode::InvalidManifest,
                "transfer manifest failed validation",
                false,
                false,
            ));
        }
        if demand.transfer.contains_secrets {
            return Err(exclude(
                c,
                ExclusionCode::SecretsInTransfer,
                "transfer payload contains secrets or credentials and cannot leave the host",
                false,
                false,
            ));
        }
        let q_mem = match c.quota_memory_free_bytes {
            Some(v) if v > 0 => v,
            _ => {
                return Err(exclude(
                    c,
                    ExclusionCode::ZeroQuota,
                    "target machine offers zero free memory quota (run `poimen mesh quota` on target)",
                    false,
                    false,
                ));
            }
        };
        let q_sess = match c.quota_max_sessions {
            Some(v) if v > 0 => v,
            _ => {
                return Err(exclude(
                    c,
                    ExclusionCode::ZeroQuota,
                    "target machine offers zero session quota",
                    false,
                    false,
                ));
            }
        };
        if c.active_sessions >= q_sess {
            return Err(exclude(
                c,
                ExclusionCode::ConcurrencyLimit,
                format!(
                    "active sessions ({}) reached quota limit ({q_sess})",
                    c.active_sessions
                ),
                false,
                false,
            ));
        }
        Some(q_mem)
    };

    if !c.deadline_feasible {
        return Err(exclude(
            c,
            ExclusionCode::DeadlineExceeded,
            "candidate cannot satisfy task deadline",
            false,
            false,
        ));
    }
    if !c.is_local
        && let Some(max_rtt) = demand.max_rtt_ms
        && c.rtt_ms.is_none_or(|rtt| rtt > max_rtt)
    {
        return Err(exclude(
            c,
            ExclusionCode::DeadlineExceeded,
            format!("remote RTT {:?} ms exceeds limit {max_rtt} ms", c.rtt_ms),
            false,
            false,
        ));
    }

    // Telemetry freshness (A23 §1: require sample <= 30 s; preserve stale data & request refresh).
    match c.sample_age_secs {
        None => {
            return Err(exclude(
                c,
                ExclusionCode::MissingTelemetry,
                "telemetry sample age is unknown; requesting fresh telemetry",
                true,
                false,
            ));
        }
        Some(age) if age > MAX_TELEMETRY_AGE_SECS => {
            return Err(exclude(
                c,
                ExclusionCode::StaleTelemetry,
                format!(
                    "telemetry sample is {age} s old (limit {MAX_TELEMETRY_AGE_SECS} s); historical metrics retained as stale and refresh requested"
                ),
                true,
                true,
            ));
        }
        Some(_) => {}
    }

    // Mandatory provider check.
    if let Some(ref req_provider) = demand.provider
        && !c.available_providers.iter().any(|p| p == req_provider)
    {
        return Err(exclude(
            c,
            ExclusionCode::ProviderUnavailable,
            format!("required provider {req_provider:?} is not available on candidate"),
            false,
            false,
        ));
    }

    // Mandatory CPU check (missing required metric is discarded, never treated as zero/infinite).
    if let Some(req_cpu) = demand.cpu_millis {
        match c.cpu_available_millis {
            None => {
                return Err(exclude(
                    c,
                    ExclusionCode::MissingCpuMetric,
                    "required CPU metric is missing",
                    true,
                    false,
                ));
            }
            Some(avail) if avail < req_cpu => {
                return Err(exclude(
                    c,
                    ExclusionCode::InsufficientCpu,
                    format!("available CPU {avail}m is below requested {req_cpu}m"),
                    false,
                    false,
                ));
            }
            Some(_) => {}
        }
    }

    // Mandatory GPU check.
    if demand.gpu_required {
        match c.gpu_available {
            None => {
                return Err(exclude(
                    c,
                    ExclusionCode::MissingGpuMetric,
                    "required GPU metric is missing",
                    true,
                    false,
                ));
            }
            Some(false) => {
                return Err(exclude(
                    c,
                    ExclusionCode::InsufficientGpu,
                    "required GPU is not available",
                    false,
                    false,
                ));
            }
            Some(true) => {}
        }
    }

    // Mandatory disk check (including transfer bytes when remote).
    let transfer_bytes = if c.is_local { 0 } else { demand.transfer.bytes };
    if let Some(req_disk) = demand.disk_bytes {
        let needed = req_disk.saturating_add(transfer_bytes);
        match c.disk_available_bytes {
            None => {
                return Err(exclude(
                    c,
                    ExclusionCode::MissingDiskMetric,
                    "required disk metric is missing",
                    true,
                    false,
                ));
            }
            Some(avail) if avail < needed => {
                return Err(exclude(
                    c,
                    ExclusionCode::InsufficientDisk,
                    format!(
                        "available disk {} MiB is below required {} MiB",
                        avail >> 20,
                        needed >> 20
                    ),
                    false,
                    false,
                ));
            }
            Some(_) => {}
        }
    }

    // Mandatory cost cap check (A23 §4: unknown cost never satisfies a mandatory cap).
    if let Some(cap) = demand.max_cost_cents {
        match c.estimated_cost_cents {
            None => {
                return Err(exclude(
                    c,
                    ExclusionCode::CostUnknown,
                    format!("estimated cost is unknown and cannot satisfy cap of {cap} cents"),
                    false,
                    false,
                ));
            }
            Some(est) if est > cap => {
                return Err(exclude(
                    c,
                    ExclusionCode::CostExceeded,
                    format!("estimated cost {est} cents exceeds cap {cap} cents"),
                    false,
                    false,
                ));
            }
            Some(_) => {}
        }
    }

    // Mandatory memory metrics: unknown memory is NEVER treated as zero (P21/A22/A23).
    let (Some(budget), Some(managed_used), Some(host_avail)) =
        (c.budget_bytes, c.managed_used_bytes, c.host_available_bytes)
    else {
        return Err(exclude(
            c,
            ExclusionCode::MissingMemoryMetric,
            "required memory telemetry (budget, managed usage, or host available) is unknown",
            true,
            false,
        ));
    };

    let p_free = compute_p(demand.role, budget, managed_used);
    let h_free = compute_h(demand.role, host_avail, c.unconsumed_reservations_bytes);
    let (eff_free, bottleneck) = effective_free(q_free, p_free, h_free);

    if eff_free < demand.memory_bytes {
        let deficit = demand.memory_bytes - eff_free;
        return Err(exclude(
            c,
            ExclusionCode::InsufficientMargin,
            format!(
                "effective free memory {} MiB (limited by {bottleneck:?}) is below demand {} MiB (deficit {} MiB)",
                eff_free >> 20,
                demand.memory_bytes >> 20,
                deficit >> 20
            ),
            false,
            false,
        ));
    }

    Ok(CandidateScore {
        machine_id: c.machine_id.clone(),
        is_local: c.is_local,
        margin_bytes: eff_free - demand.memory_bytes,
        effective_free_bytes: eff_free,
        active_sessions: c.active_sessions,
        q_free_bytes: q_free,
        p_free_bytes: p_free,
        h_free_bytes: h_free,
        bottleneck,
        transfer_bytes,
    })
}

/// A23 ordering shared by full snapshots and caller-scoped reports.
pub fn rank_key(margin: u64, sessions: u32, id: &str) -> (std::cmp::Reverse<u64>, u32, &str) {
    (std::cmp::Reverse(margin), sessions, id)
}

fn compare_scores(a: &CandidateScore, b: &CandidateScore) -> Ordering {
    rank_key(a.margin_bytes, a.active_sessions, &a.machine_id).cmp(&rank_key(
        b.margin_bytes,
        b.active_sessions,
        &b.machine_id,
    ))
}

/// Compare exact ratios. Missing telemetry cannot clear the pressure latch.
pub fn memory_pressure(
    total: u64,
    available: u64,
    high: u8,
    recovery: u8,
    was_high: bool,
) -> Option<bool> {
    if total == 0 || available > total || high > 100 || recovery >= high {
        return None;
    }
    let used = u128::from(total - available) * 100;
    let total = u128::from(total);
    Some(used >= total * u128::from(high) || (was_high && used > total * u128::from(recovery)))
}

/// Apply hard filters, score valid candidates, explain every exclusion, tie-break deterministically,
/// and summarize the data that will move (A10 / A23).
pub fn propose_machine(
    demand: &PlacementDemand,
    candidates: &[CandidateMachine],
) -> PlacementProposal {
    let mut eligible = Vec::new();
    let mut excluded = Vec::new();

    for c in candidates {
        match evaluate_candidate(demand, c) {
            Ok(score) => eligible.push(score),
            Err(ex) => excluded.push(ex),
        }
    }

    eligible.sort_by(compare_scores);
    excluded.sort_by(|a, b| a.machine_id.cmp(&b.machine_id));

    let (selected, tie_break, tie_break_detail) = match eligible.as_slice() {
        [] => (
            None,
            None,
            "no eligible machine satisfied hard filters and memory margin".into(),
        ),
        [winner] => (
            Some(winner.clone()),
            Some(TieBreakReason::OnlyCandidate),
            format!(
                "selected {} as the only eligible candidate (margin {} MiB, {} active sessions)",
                winner.machine_id,
                winner.margin_bytes >> 20,
                winner.active_sessions
            ),
        ),
        [winner, runner_up, ..] => {
            let (reason, detail) = if winner.margin_bytes > runner_up.margin_bytes {
                (
                    TieBreakReason::HigherMargin,
                    format!(
                        "selected {} by higher memory margin ({} MiB vs {} MiB on {})",
                        winner.machine_id,
                        winner.margin_bytes >> 20,
                        runner_up.margin_bytes >> 20,
                        runner_up.machine_id
                    ),
                )
            } else if winner.active_sessions < runner_up.active_sessions {
                (
                    TieBreakReason::FewerSessions,
                    format!(
                        "margins tied at {} MiB; selected {} by fewer active sessions ({} vs {} on {})",
                        winner.margin_bytes >> 20,
                        winner.machine_id,
                        winner.active_sessions,
                        runner_up.active_sessions,
                        runner_up.machine_id
                    ),
                )
            } else {
                (
                    TieBreakReason::StableId,
                    format!(
                        "margins ({} MiB) and active sessions ({}) tied; selected {} by stable machine_id before {}",
                        winner.margin_bytes >> 20,
                        winner.active_sessions,
                        winner.machine_id,
                        runner_up.machine_id
                    ),
                )
            };
            (Some(winner.clone()), Some(reason), detail)
        }
    };

    let data_to_move = match &selected {
        Some(win) if !win.is_local => TransferPlan {
            will_transfer: demand.transfer.bytes > 0 || demand.transfer.files > 0,
            bytes: demand.transfer.bytes,
            files: demand.transfer.files,
            destination: Some(win.machine_id.clone()),
        },
        Some(win) => TransferPlan {
            will_transfer: false,
            bytes: 0,
            files: 0,
            destination: Some(win.machine_id.clone()),
        },
        None => TransferPlan {
            will_transfer: false,
            bytes: 0,
            files: 0,
            destination: None,
        },
    };

    PlacementProposal {
        selected,
        tie_break,
        tie_break_detail,
        candidates: eligible,
        excluded,
        data_to_move,
        requires_confirmation: true,
        never_migrates_live_processes: true,
    }
}

/// Revalidate demand on destination machine B with current local measurements right before
/// reserving capacity (A23 §5). If free quota or capacity fell below demand, returns
/// [`RevalidationOutcome::CapacityWait`] so the attempt stays queued without starting a process.
pub fn revalidate_at_target(
    demand: &PlacementDemand,
    target: &CandidateMachine,
) -> RevalidationOutcome {
    match evaluate_candidate(demand, target) {
        Ok(score) => RevalidationOutcome::Admitted { score },
        Err(ex) => match ex.code {
            ExclusionCode::InsufficientMargin
            | ExclusionCode::ConcurrencyLimit
            | ExclusionCode::StaleTelemetry
            | ExclusionCode::MissingTelemetry
            | ExclusionCode::MissingMemoryMetric => {
                let deficit = if ex.code == ExclusionCode::InsufficientMargin {
                    let q = if target.is_local {
                        None
                    } else {
                        target.quota_memory_free_bytes
                    };
                    if let (Some(b), Some(u), Some(h_avail)) = (
                        target.budget_bytes,
                        target.managed_used_bytes,
                        target.host_available_bytes,
                    ) {
                        let p = compute_p(demand.role, b, u);
                        let h =
                            compute_h(demand.role, h_avail, target.unconsumed_reservations_bytes);
                        let (eff, _) = effective_free(q, p, h);
                        Some(demand.memory_bytes.saturating_sub(eff))
                    } else {
                        None
                    }
                } else {
                    None
                };
                RevalidationOutcome::CapacityWait {
                    code: ex.code,
                    reason: ex.reason,
                    deficit_bytes: deficit,
                }
            }
            _ => RevalidationOutcome::Rejected {
                code: ex.code,
                reason: ex.reason,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;

    fn worker_demand_4gib_2cpu() -> PlacementDemand {
        PlacementDemand {
            memory_bytes: 4 * GIB,
            cpu_millis: Some(2000),
            disk_bytes: Some(512 * MIB),
            gpu_required: false,
            provider: Some("claude".into()),
            role: PlacementRole::Worker,
            transfer: TransferSummary {
                files: 12,
                bytes: 2 * MIB,
                manifest_valid: true,
                contains_secrets: false,
            },
            max_cost_cents: None,
            max_rtt_ms: None,
        }
    }

    fn machine_with_exact_p_h(
        id: &str,
        is_local: bool,
        q_free: Option<u64>,
        p_free: u64,
        h_free: u64,
        sessions: u32,
        age_secs: u64,
    ) -> CandidateMachine {
        // Choose budget so that 85% of budget equals p_free + managed_used.
        // Using managed_used = 0 and budget = ceil(p_free * 100 / 85) -> exact when p_free is multiple of 85,
        // or set budget = 20 * GIB (85% = 17 GiB) and managed_used = 17 * GIB - p_free!
        let budget = 20 * GIB;
        let worker_cap = budget * WORKER_BUDGET_SHARE_PCT / 100; // 17 GiB
        let managed_used = worker_cap.saturating_sub(p_free);
        let host_avail = h_free + WORKER_HOST_HEADROOM_BYTES;
        CandidateMachine {
            machine_id: id.into(),
            is_local,
            online: true,
            execution_authorized: true,
            sample_age_secs: Some(age_secs),
            quota_memory_free_bytes: q_free,
            quota_max_sessions: q_free.map(|_| 4),
            active_sessions: sessions,
            budget_bytes: Some(budget),
            managed_used_bytes: Some(managed_used),
            host_available_bytes: Some(host_avail),
            unconsumed_reservations_bytes: 0,
            cpu_available_millis: Some(4000),
            disk_available_bytes: Some(20 * GIB),
            gpu_available: Some(false),
            available_providers: vec!["claude".into(), "simulator".into()],
            estimated_cost_cents: Some(50),
            rtt_ms: (!is_local).then_some(15),
            deadline_feasible: true,
        }
    }

    #[test]
    fn a23_four_gib_example_selects_b_discards_a_and_stale_c_and_revalidates_quota_drop() {
        let demand = worker_demand_4gib_2cpu();
        // A: local with only 3 GiB free before demand (cannot fit 4 GiB).
        let a = machine_with_exact_p_h("machine-a", true, None, 3 * GIB, 3 * GIB, 1, 5);
        // B: remote with Q=6 GiB, P=7 GiB, H=8 GiB -> effective 6 GiB -> 2 GiB margin.
        let mut b =
            machine_with_exact_p_h("machine-b", false, Some(6 * GIB), 7 * GIB, 8 * GIB, 2, 10);
        // C: remote with 12 GiB historical, but sample is 90 s old (> 30 s limit).
        let c = machine_with_exact_p_h(
            "machine-c",
            false,
            Some(12 * GIB),
            12 * GIB,
            12 * GIB,
            0,
            90,
        );

        let p1 = propose_machine(&demand, &[a.clone(), b.clone(), c.clone()]);
        let p2 = propose_machine(&demand, &[c.clone(), a.clone(), b.clone()]);
        assert_eq!(
            p1, p2,
            "identical snapshots in any order must give the exact same proposal"
        );

        let selected = p1.selected.as_ref().expect("B must be selected");
        assert_eq!(selected.machine_id, "machine-b");
        assert_eq!(selected.margin_bytes, 2 * GIB);
        assert_eq!(selected.q_free_bytes, Some(6 * GIB));
        assert_eq!(selected.p_free_bytes, 7 * GIB);
        assert_eq!(selected.h_free_bytes, 8 * GIB);
        assert_eq!(selected.bottleneck, MarginBottleneck::Quota);
        assert_eq!(p1.tie_break, Some(TieBreakReason::OnlyCandidate));
        assert!(p1.requires_confirmation);
        assert!(p1.never_migrates_live_processes);

        // Data to move is explicitly reported for remote selection.
        assert!(p1.data_to_move.will_transfer);
        assert_eq!(p1.data_to_move.bytes, 2 * MIB);
        assert_eq!(p1.data_to_move.files, 12);
        assert_eq!(p1.data_to_move.destination.as_deref(), Some("machine-b"));

        // A excluded for insufficient margin (coordinator stays local).
        let ex_a = p1
            .excluded
            .iter()
            .find(|e| e.machine_id == "machine-a")
            .expect("A must be excluded");
        assert_eq!(ex_a.code, ExclusionCode::InsufficientMargin);
        assert!(!ex_a.refresh_telemetry);

        // C excluded for stale telemetry (90 s > 30 s), requesting refresh & preserving stale data.
        let ex_c = p1
            .excluded
            .iter()
            .find(|e| e.machine_id == "machine-c")
            .expect("C must be excluded");
        assert_eq!(ex_c.code, ExclusionCode::StaleTelemetry);
        assert!(ex_c.refresh_telemetry);
        assert!(ex_c.stale_telemetry_retained);
        assert_eq!(ex_c.sample_age_secs, Some(90));
        assert_eq!(
            ex_c.retained_available_bytes,
            Some(12 * GIB + WORKER_HOST_HEADROOM_BYTES)
        );

        // A23 §5 revalidation: B passes at 6 GiB, then free quota drops to 3 GiB -> capacity_wait.
        assert!(matches!(
            revalidate_at_target(&demand, &b),
            RevalidationOutcome::Admitted { .. }
        ));
        b.quota_memory_free_bytes = Some(3 * GIB);
        match revalidate_at_target(&demand, &b) {
            RevalidationOutcome::CapacityWait {
                code,
                deficit_bytes,
                ..
            } => {
                assert_eq!(code, ExclusionCode::InsufficientMargin);
                assert_eq!(deficit_bytes, Some(GIB));
            }
            other => panic!("expected CapacityWait when B's quota drops to 3 GiB, got {other:?}"),
        }
    }

    #[test]
    fn tie_breaks_by_margin_then_sessions_then_stable_id_and_revalidates_quota() {
        let demand = worker_demand_4gib_2cpu();
        // Equal 2 GiB margin (6 GiB free - 4 GiB demand):
        // z-node has 1 session, a-node and b-node both have 1 session -> stable_id picks a-node!
        let n_busy =
            machine_with_exact_p_h("0001-busy", false, Some(6 * GIB), 7 * GIB, 8 * GIB, 3, 4);
        let n_b = machine_with_exact_p_h("b000-peer", false, Some(6 * GIB), 7 * GIB, 8 * GIB, 1, 4);
        let mut n_a =
            machine_with_exact_p_h("a000-peer", false, Some(6 * GIB), 7 * GIB, 8 * GIB, 1, 4);

        // First: margin tied, sessions break tie between n_busy (3) and n_b (1).
        let p_sess = propose_machine(&demand, &[n_busy.clone(), n_b.clone()]);
        assert_eq!(p_sess.selected.as_ref().unwrap().machine_id, "b000-peer");
        assert_eq!(p_sess.tie_break, Some(TieBreakReason::FewerSessions));

        // Second: margin AND sessions tied between a000-peer and b000-peer -> stable_id wins.
        let p_id = propose_machine(&demand, &[n_b.clone(), n_a.clone(), n_busy]);
        assert_eq!(p_id.selected.as_ref().unwrap().machine_id, "a000-peer");
        assert_eq!(p_id.tie_break, Some(TieBreakReason::StableId));
        assert_eq!(
            p_id.candidates
                .iter()
                .map(|c| c.machine_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a000-peer", "b000-peer", "0001-busy"]
        );

        // Revalidate quota at winner a000-peer: if quota was revoked (0) -> Rejected(ZeroQuota).
        n_a.quota_memory_free_bytes = Some(0);
        assert!(matches!(
            revalidate_at_target(&demand, &n_a),
            RevalidationOutcome::Rejected {
                code: ExclusionCode::ZeroQuota,
                ..
            }
        ));
    }

    #[test]
    fn hard_filters_reject_unknown_metrics_zero_quota_unknown_cost_and_secrets() {
        let mut demand = worker_demand_4gib_2cpu();
        demand.gpu_required = true;
        demand.max_cost_cents = Some(100);

        // Unknown memory is NEVER treated as zero.
        let mut no_mem =
            machine_with_exact_p_h("m-nomem", false, Some(8 * GIB), 8 * GIB, 8 * GIB, 0, 5);
        no_mem.gpu_available = Some(true);
        no_mem.host_available_bytes = None;

        // Zero quota remote host.
        let mut no_quota =
            machine_with_exact_p_h("m-noquota", false, Some(0), 8 * GIB, 8 * GIB, 0, 5);
        no_quota.gpu_available = Some(true);

        // Unknown cost cannot satisfy mandatory cap.
        let mut no_cost =
            machine_with_exact_p_h("m-nocost", false, Some(8 * GIB), 8 * GIB, 8 * GIB, 0, 5);
        no_cost.gpu_available = Some(true);
        no_cost.estimated_cost_cents = None;

        // Missing GPU metric discarded.
        let mut no_gpu =
            machine_with_exact_p_h("m-nogpu", false, Some(8 * GIB), 8 * GIB, 8 * GIB, 0, 5);
        no_gpu.gpu_available = None;

        let prop = propose_machine(&demand, &[no_mem, no_quota, no_cost, no_gpu]);
        assert!(prop.selected.is_none());
        let code_of = |id: &str| {
            prop.excluded
                .iter()
                .find(|e| e.machine_id == id)
                .unwrap()
                .code
        };
        assert_eq!(code_of("m-nomem"), ExclusionCode::MissingMemoryMetric);
        assert_eq!(code_of("m-noquota"), ExclusionCode::ZeroQuota);
        assert_eq!(code_of("m-nocost"), ExclusionCode::CostUnknown);
        assert_eq!(code_of("m-nogpu"), ExclusionCode::MissingGpuMetric);

        // Secrets in transfer block remote hosts while still allowing local execution (0 bytes moved).
        let mut secret_demand = worker_demand_4gib_2cpu();
        secret_demand.transfer.contains_secrets = true;
        let local_ok = machine_with_exact_p_h("local-host", true, None, 8 * GIB, 8 * GIB, 0, 1);
        let remote_ok =
            machine_with_exact_p_h("remote-host", false, Some(8 * GIB), 8 * GIB, 8 * GIB, 0, 1);
        let p = propose_machine(&secret_demand, &[local_ok, remote_ok]);
        assert_eq!(p.selected.as_ref().unwrap().machine_id, "local-host");
        assert!(!p.data_to_move.will_transfer);
        assert_eq!(p.data_to_move.bytes, 0);
        assert_eq!(
            p.excluded
                .iter()
                .find(|e| e.machine_id == "remote-host")
                .unwrap()
                .code,
            ExclusionCode::SecretsInTransfer
        );
    }

    #[test]
    fn worker_enforces_85_percent_budget_share_and_256_mib_host_floor() {
        let m = CandidateMachine {
            machine_id: "m-budget".into(),
            is_local: true,
            online: true,
            execution_authorized: true,
            sample_age_secs: Some(1),
            quota_memory_free_bytes: None,
            quota_max_sessions: None,
            active_sessions: 0,
            budget_bytes: Some(10_000 * MIB),
            managed_used_bytes: Some(0),
            host_available_bytes: Some(10_000 * MIB),
            unconsumed_reservations_bytes: 0,
            cpu_available_millis: None,
            disk_available_bytes: None,
            gpu_available: None,
            available_providers: Vec::new(),
            estimated_cost_cents: None,
            rtt_ms: Some(0),
            deadline_feasible: true,
        };
        let worker_demand = PlacementDemand {
            memory_bytes: 500 * MIB,
            cpu_millis: None,
            disk_bytes: None,
            gpu_required: false,
            provider: None,
            role: PlacementRole::Worker,
            transfer: TransferSummary::empty_valid(),
            max_cost_cents: None,
            max_rtt_ms: None,
        };
        let pw = propose_machine(&worker_demand, std::slice::from_ref(&m));
        let sw = pw.selected.unwrap();
        assert_eq!(
            sw.p_free_bytes,
            8_500 * MIB,
            "Worker P must reserve 15% for Lead"
        );
        assert_eq!(
            sw.h_free_bytes,
            (10_000 - 256) * MIB,
            "Worker H must keep 256 MiB floor"
        );

        let mut lead_demand = worker_demand;
        lead_demand.role = PlacementRole::Lead;
        let pl = propose_machine(&lead_demand, &[m]);
        let sl = pl.selected.unwrap();
        assert_eq!(sl.p_free_bytes, 10_000 * MIB, "Lead P uses full budget");
        assert_eq!(
            sl.h_free_bytes,
            (10_000 - 128) * MIB,
            "Lead H keeps 128 MiB floor"
        );
    }
}
