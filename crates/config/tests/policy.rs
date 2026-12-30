//! Acceptance tests for user-scoped autonomy policies, preview evaluation, and strict bounds
//! (host, data, duration, cost, concurrency) (P25 / #171 · A21, A23, A24, A26).

use poimen_config::{
    AutonomyOutcome, AutonomyRequest, PolicyViolation, evaluate_autonomy, resolve,
};

const USER_POLICY_TOML: &str = r#"
schema_version = 1

[autonomy.nightly-ci]
enabled = true
allowed_hosts = ["local", "b1b2c3d4"]
allowed_providers = ["claude"]
max_transfer_bytes = 1048576
max_duration_secs = 600
max_cost_cents = 150
max_concurrent = 2
"#;

#[test]
fn parses_user_autonomy_policy_and_rejects_project_override() {
    let resolved = resolve(Some((USER_POLICY_TOML, "user.toml")), None).unwrap();
    let policy = resolved
        .config
        .autonomy
        .get("nightly-ci")
        .expect("policy parsed");
    assert!(policy.enabled);
    assert_eq!(policy.allowed_hosts, vec!["local", "b1b2c3d4"]);
    assert_eq!(policy.allowed_providers, vec!["claude"]);
    assert_eq!(policy.max_transfer_bytes, 1_048_576);
    assert_eq!(policy.max_duration_secs, 600);
    assert_eq!(policy.max_cost_cents, Some(150));
    assert_eq!(policy.max_concurrent, 2);

    // Project files MUST NEVER define or modify autonomy policies.
    let project_attack = r#"
schema_version = 1

[autonomy.nightly-ci]
enabled = true
allowed_hosts = ["local"]
allowed_providers = ["claude"]
max_duration_secs = 3600
max_concurrent = 10
"#;
    let err = resolve(
        Some((USER_POLICY_TOML, "user.toml")),
        Some((project_attack, ".poimen/config.toml")),
    )
    .unwrap_err();
    assert_eq!(err.key.as_deref(), Some("autonomy"));
    assert!(err.message.contains("user scope only"), "{err}");
}

#[test]
fn out_of_budget_waits_for_authorization_and_unknown_mandatory_cost_never_starts_or_swaps() {
    let resolved = resolve(Some((USER_POLICY_TOML, "user.toml")), None).unwrap();
    let mut policy = resolved.config.autonomy["nightly-ci"].clone();

    let base_req = AutonomyRequest {
        host: "b1b2c3d4e5f6".into(),
        is_local: false,
        provider: "claude".into(),
        transfer_bytes: 512 * 1024,
        contains_secrets: false,
        estimated_duration_secs: 300,
        estimated_cost_cents: Some(100),
        active_concurrent: 1,
    };

    // 1. Within all bounds -> Authorized, no provider swap.
    let ok = evaluate_autonomy(&policy, &base_req);
    assert_eq!(ok.outcome, AutonomyOutcome::Authorized);
    assert!(ok.auto_launch_allowed);
    assert!(!ok.provider_substituted);
    assert!(ok.summary.is_ascii());

    // 2. Out of cost budget (200 > 150) -> waits for authorization, never auto-launches.
    let mut over_cost = base_req.clone();
    over_cost.estimated_cost_cents = Some(200);
    let wait_cost = evaluate_autonomy(&policy, &over_cost);
    assert!(!wait_cost.auto_launch_allowed);
    assert!(!wait_cost.provider_substituted);
    match wait_cost.outcome {
        AutonomyOutcome::AwaitingAuthorization { violations } => {
            assert!(violations.contains(&PolicyViolation::CostBudgetExceeded {
                estimated_cents: 200,
                max_cost_cents: 150,
            }));
        }
        other => panic!("expected AwaitingAuthorization, got {other:?}"),
    }

    // 3. Unknown mandatory cost (`None` while `max_cost_cents = Some(150)`) ->
    //    MUST NOT launch AND MUST NOT substitute provider!
    let mut unknown_cost = base_req.clone();
    unknown_cost.estimated_cost_cents = None;
    let wait_unknown = evaluate_autonomy(&policy, &unknown_cost);
    assert!(!wait_unknown.auto_launch_allowed);
    assert!(!wait_unknown.provider_substituted);
    match wait_unknown.outcome {
        AutonomyOutcome::AwaitingAuthorization { violations } => {
            assert!(violations.contains(&PolicyViolation::UnknownMandatoryCost {
                max_cost_cents: 150,
            }));
        }
        other => panic!("expected AwaitingAuthorization for unknown cost, got {other:?}"),
    }

    // 4. Transfer, duration, concurrency, host, and provider bounds all require approval.
    let mut multi_bad = AutonomyRequest {
        host: "deadbeef9999".into(),
        is_local: false,
        provider: "codex".into(),
        transfer_bytes: 2 * 1024 * 1024,
        contains_secrets: false,
        estimated_duration_secs: 900,
        estimated_cost_cents: Some(100),
        active_concurrent: 2,
    };
    let wait_multi = evaluate_autonomy(&policy, &multi_bad);
    assert!(!wait_multi.auto_launch_allowed);
    assert!(!wait_multi.provider_substituted);
    match wait_multi.outcome {
        AutonomyOutcome::AwaitingAuthorization { violations } => {
            assert_eq!(violations.len(), 5, "{violations:?}");
        }
        other => panic!("expected 5 violations, got {other:?}"),
    }

    // 5. Secrets leaving the host are unconditionally blocked.
    multi_bad.contains_secrets = true;
    let blocked_sec = evaluate_autonomy(&policy, &multi_bad);
    assert_eq!(blocked_sec.outcome, AutonomyOutcome::BlockedSecrets);
    assert!(!blocked_sec.auto_launch_allowed);

    // 6. Disabling the policy halts all new assignments immediately.
    policy.enabled = false;
    let disabled = evaluate_autonomy(&policy, &base_req);
    assert_eq!(disabled.outcome, AutonomyOutcome::BlockedDisabled);
    assert!(!disabled.auto_launch_allowed);
    assert!(!disabled.provider_substituted);
}

#[test]
fn pressure_is_opt_in_at_user_scope_and_requires_hysteresis() {
    let policy = |high, low| {
        format!(
            "{USER_POLICY_TOML}\n[autonomy.nightly-ci.pressure]\nhigh_percent={high}\nrecovery_percent={low}\n"
        )
    };
    assert!(
        resolve(Some((USER_POLICY_TOML, "user")), None)
            .unwrap()
            .config
            .autonomy["nightly-ci"]
            .pressure
            .is_none()
    );
    let text = policy(80, 70);
    assert_eq!(
        resolve(Some((&text, "user")), None)
            .unwrap()
            .config
            .autonomy["nightly-ci"]
            .pressure
            .unwrap()
            .high_percent,
        80
    );
    assert!(resolve(None, Some((&text, "project"))).is_err());
    for bad in [policy(80, 80), policy(80, 90), policy(101, 80)] {
        assert!(resolve(Some((&bad, "user")), None).is_err());
    }
}
