use poimen_sdk::{
    AdmissionDecision, AdmissionRequest, CleanupCapability, CleanupReport, HostMemorySnapshot,
    PoimenClient, ReclaimAction, ResourceGovernor, ResourceRole, SUPPORTED_VERSIONS, SessionId,
    SessionResourceSnapshot,
};
use std::sync::Mutex;

/// Minimal external implementation proving an independent crate can implement `ResourceGovernor`
/// using only the public `poimen-sdk` API without private packages or desktop libraries.
pub struct BudgetGovernor {
    recorded: Mutex<Vec<CleanupReport>>,
}

impl Default for BudgetGovernor {
    fn default() -> Self {
        Self {
            recorded: Mutex::new(Vec::new()),
        }
    }
}

impl BudgetGovernor {
    pub fn recorded_reports(&self) -> Vec<CleanupReport> {
        self.recorded.lock().unwrap().clone()
    }
}

impl ResourceGovernor for BudgetGovernor {
    fn name(&self) -> &'static str {
        "external-budget-governor"
    }

    fn admit(
        &self,
        req: &AdmissionRequest,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> AdmissionDecision {
        let used: u64 = sessions.iter().map(|s| s.effective_memory_bytes()).sum();
        if used.saturating_add(req.estimated_bytes) > host.budget_bytes {
            AdmissionDecision::Queue {
                reason: "queued: resource_capacity".to_string(),
            }
        } else {
            AdmissionDecision::Allow
        }
    }

    fn plan_reclaim(
        &self,
        host: &HostMemorySnapshot,
        sessions: &[SessionResourceSnapshot],
    ) -> Vec<ReclaimAction> {
        let used: u64 = sessions.iter().map(|s| s.effective_memory_bytes()).sum();
        if used <= host.budget_bytes {
            return Vec::new();
        }
        sessions
            .iter()
            .filter(|s| s.role == ResourceRole::Idle && !s.has_unsaved_work && s.scrollback_bytes > 0)
            .map(|s| ReclaimAction::SpillScrollbackToDisk {
                session: s.session,
                reason: "host over budget".to_string(),
            })
            .collect()
    }

    fn record_cleanup(&self, report: &CleanupReport) {
        self.recorded.lock().unwrap().push(report.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn external_crate_exercises_public_sdk_client_and_governor_trait() {
        assert_eq!(SUPPORTED_VERSIONS, &[1]);
        // Public client type is constructible/callable without pulling private crates.
        assert!(PoimenClient::connect(Path::new("/nonexistent/poimen.sock")).is_err());

        let gov = BudgetGovernor::default();
        assert_eq!(gov.name(), "external-budget-governor");
        let host = HostMemorySnapshot {
            total_bytes: 16 * 1024 * 1024 * 1024,
            available_bytes: 4 * 1024 * 1024 * 1024,
            budget_bytes: 200 * 1024 * 1024,
        };
        let idle = SessionResourceSnapshot {
            session: SessionId::new(1),
            role: ResourceRole::Idle,
            has_unsaved_work: false,
            rss_bytes: 180 * 1024 * 1024,
            cgroup_memory_bytes: Some(180 * 1024 * 1024),
            scrollback_bytes: 12 * 1024 * 1024,
            descendant_count: 1,
            idle_secs: 600,
        };
        assert!(matches!(
            gov.admit(
                &AdmissionRequest {
                    role: ResourceRole::Worker,
                    estimated_bytes: 50 * 1024 * 1024,
                },
                &host,
                std::slice::from_ref(&idle),
            ),
            AdmissionDecision::Queue { .. }
        ));

        let report = CleanupReport {
            session: SessionId::new(1),
            capability: CleanupCapability::CgroupV2Delegated,
            reaped_pids: vec![1234],
            surviving_pids: Vec::new(),
            reclaimed_bytes: 180 * 1024 * 1024,
            note: None,
        };
        gov.record_cleanup(&report);
        assert_eq!(gov.recorded_reports().len(), 1);
    }
}
