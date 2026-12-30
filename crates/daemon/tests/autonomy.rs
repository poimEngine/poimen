//! Integration tests for `AutonomyController`: preview without side effects, durable audit log
//! of policy decisions, disabling stopping new assignments, unknown mandatory cost blocking
//! without provider swap, and journal reconstruction (P25 / #171 · A21, A23, A24, A26).

use poimen_config::{AutonomyOutcome, AutonomyPolicy, AutonomyRequest, PolicyViolation};
use poimen_daemon::Store;
use poimen_daemon::controllers::autonomy::AutonomyController;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use uuid::Uuid;

struct TempRuntime(PathBuf);
impl TempRuntime {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "poimen-autonomy-test-{label}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self(dir)
    }
}
impl Drop for TempRuntime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_policy(enabled: bool) -> AutonomyPolicy {
    AutonomyPolicy {
        name: "auto-tests".into(),
        enabled,
        pressure: None,
        allowed_hosts: vec!["local".into(), "peer-b".into()],
        allowed_providers: vec!["claude".into()],
        max_transfer_bytes: 1024 * 1024,
        max_duration_secs: 600,
        max_cost_cents: Some(100),
        max_concurrent: 2,
    }
}

#[test]
fn records_decisions_blocks_unknown_cost_and_stops_when_disabled_and_survives_journal() {
    let rt = TempRuntime::new("decisions");
    let mut store = Store::open(&rt.0).unwrap();
    let mut policy = sample_policy(true);

    let ok_req = AutonomyRequest {
        host: "peer-b".into(),
        is_local: false,
        provider: "claude".into(),
        transfer_bytes: 4096,
        contains_secrets: false,
        estimated_duration_secs: 120,
        estimated_cost_cents: Some(45),
        active_concurrent: 0,
    };

    // 1. Preview leaves ZERO audit rows in the store.
    let preview = AutonomyController::preview(&policy, &ok_req);
    assert!(preview.auto_launch_allowed);
    assert!(!preview.provider_substituted);
    assert!(
        AutonomyController::list_decisions(&store, None)
            .unwrap()
            .is_empty()
    );

    // 2. Authorized request is recorded and allowed.
    let d1 = AutonomyController::evaluate_and_record(&store, &policy, &ok_req, "operator", 1_000)
        .unwrap();
    assert_eq!(d1.preview.outcome, AutonomyOutcome::Authorized);
    assert!(d1.preview.auto_launch_allowed);

    // 3. Out-of-budget request waits for authorization and is logged.
    let mut over_budget = ok_req.clone();
    over_budget.estimated_cost_cents = Some(250);
    let d2 =
        AutonomyController::evaluate_and_record(&store, &policy, &over_budget, "scheduler", 1_010)
            .unwrap();
    assert!(!d2.preview.auto_launch_allowed);
    assert!(!d2.preview.provider_substituted);
    assert!(matches!(
        d2.preview.outcome,
        AutonomyOutcome::AwaitingAuthorization { .. }
    ));

    // 4. Unknown mandatory cost NEVER launches and NEVER substitutes provider.
    let mut unknown_cost = ok_req.clone();
    unknown_cost.estimated_cost_cents = None;
    let d3 =
        AutonomyController::evaluate_and_record(&store, &policy, &unknown_cost, "scheduler", 1_020)
            .unwrap();
    assert!(!d3.preview.auto_launch_allowed);
    assert!(!d3.preview.provider_substituted);
    match d3.preview.outcome {
        AutonomyOutcome::AwaitingAuthorization { ref violations } => {
            assert!(violations.contains(&PolicyViolation::UnknownMandatoryCost {
                max_cost_cents: 100,
            }));
        }
        ref other => panic!("expected UnknownMandatoryCost, got {other:?}"),
    }

    // 5. Disabling the policy stops all new assignments immediately (even previously allowed req).
    policy.enabled = false;
    let d4 = AutonomyController::evaluate_and_record(&store, &policy, &ok_req, "scheduler", 1_030)
        .unwrap();
    assert_eq!(d4.preview.outcome, AutonomyOutcome::BlockedDisabled);
    assert!(!d4.preview.auto_launch_allowed);
    assert!(!d4.preview.provider_substituted);

    let decisions = AutonomyController::list_decisions(&store, Some("auto-tests")).unwrap();
    assert_eq!(decisions.len(), 4);
    assert_eq!(
        decisions
            .iter()
            .map(|d| d.outcome.as_str())
            .collect::<Vec<_>>(),
        vec![
            "authorized",
            "awaiting_authorization",
            "awaiting_authorization",
            "blocked_disabled"
        ]
    );
    assert!(decisions.iter().all(|d| !d.provider_substituted));

    // Journal rebuild preserves every decision record identically.
    store.rebuild_projection().unwrap();
    assert_eq!(
        AutonomyController::list_decisions(&store, Some("auto-tests")).unwrap(),
        decisions
    );
}
