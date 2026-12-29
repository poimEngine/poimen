//! Validation of all 13 A20/P28 built-in templates plus the Shepherd-compatible
//! multi-agent patterns and skills, and rejection of generated plans requesting extra permissions.

use poimen_config::{
    Config, PermissionCeiling, builtin_patterns, builtin_roles, builtin_skills,
    builtin_typed_templates, patterns,
};
use std::path::Path;

const POIMEN_ORDERED_TEMPLATES: &[&str] = &["feature-flow", "bugfix-fast", "audit-hardening"];

const POIMEN_TYPED_TEMPLATES: &[&str] = &[
    "coordinator-workers",
    "hierarchy",
    "blackboard",
    "proposal-selection",
    "iterative-review",
    "tests-first",
    "independent-tests",
    "mutation-testing",
    "module-coverage",
    "memory-debugging",
];

const SHEPHERD_EXTRA_TEMPLATES: &[&str] = &[
    "orchestrator-worker",
    "hierarchical",
    "market",
    "reflection-loop",
    "tdd",
    "agentcoder",
    "planner-workers-reviewer",
    "self-debug",
];

#[test]
fn all_thirteen_a20_and_shepherd_templates_are_valid_and_bounded() {
    let cfg = Config::default();
    let ordered = builtin_patterns();
    for name in POIMEN_ORDERED_TEMPLATES {
        let spec = ordered
            .get(*name)
            .unwrap_or_else(|| panic!("missing ordered built-in template {name}"));
        assert!(!spec.description.trim().is_empty());
        assert!(!spec.steps.is_empty());
        for step in &spec.steps {
            assert!(
                cfg.roles.contains_key(&step.role),
                "ordered template {name} references unknown role {}",
                step.role
            );
        }
    }

    let typed = builtin_typed_templates();
    assert_eq!(
        ordered.len() + typed.len(),
        POIMEN_ORDERED_TEMPLATES.len()
            + POIMEN_TYPED_TEMPLATES.len()
            + SHEPHERD_EXTRA_TEMPLATES.len()
    );

    for name in POIMEN_TYPED_TEMPLATES
        .iter()
        .chain(SHEPHERD_EXTRA_TEMPLATES.iter())
    {
        let flow = typed
            .get(name)
            .unwrap_or_else(|| panic!("missing typed built-in template {name}"));
        flow.validate()
            .unwrap_or_else(|e| panic!("template {name} failed validate: {e}"));
        assert!(
            flow.description
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty()),
            "template {name} must carry a description"
        );
        assert!(
            flow.max_attempts.is_some_and(|a| (1..=10).contains(&a)),
            "template {name} must bound max_attempts"
        );
        assert!(
            flow.timeout_secs.is_some_and(|t| (1..=7200).contains(&t)),
            "template {name} must bound timeout_secs"
        );
        patterns::validate_against_ceiling(flow, &cfg, PermissionCeiling::Full, true)
            .unwrap_or_else(|e| panic!("template {name} failed ceiling check: {e}"));
        for node in &flow.nodes {
            assert!(
                node.max_permission_ceiling.is_some(),
                "template {name} node {} must declare max_permission_ceiling",
                node.id
            );
            assert!(flow.effective_max_attempts(node) >= 1);
            assert!(flow.effective_timeout_secs(node) >= 1);
        }
        // JSON round-trip preserves exact structure and bounds.
        let bytes = flow.to_json().expect("serialize template");
        assert_eq!(patterns::parse_json(&bytes).unwrap(), *flow);
    }
}

#[test]
fn fixtures_load_and_extra_permission_plans_are_rejected() {
    let cfg = Config::default();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flows");

    for ok_fixture in [
        "review.json",
        "review.toml",
        "hierarchy.toml",
        "blackboard.toml",
        "proposal-selection.toml",
        "bounded-timeout.toml",
    ] {
        let flow = patterns::load(&dir.join(ok_fixture))
            .unwrap_or_else(|e| panic!("fixture {ok_fixture} failed to load: {e}"));
        patterns::validate_against_ceiling(&flow, &cfg, PermissionCeiling::Full, true)
            .unwrap_or_else(|e| panic!("fixture {ok_fixture} failed ceiling validation: {e}"));
    }

    // Negative fixture: node `review` declares `max_permission_ceiling = "deny"` but assigns `brain`.
    let bad = patterns::load(&dir.join("extra-permissions.json")).unwrap();
    let err =
        patterns::validate_against_ceiling(&bad, &cfg, PermissionCeiling::Full, true).unwrap_err();
    assert!(
        err.contains("max_permission_ceiling") && err.contains("review"),
        "unexpected error: {err}"
    );

    // Generated plan exceeding caller's authorized ceiling (Edit) or can_spawn=false must be rejected,
    // even when nodes omit `max_permission_ceiling`.
    let hierarchy = builtin_typed_templates()["hierarchy"].clone();
    let mut undeclared = hierarchy.clone();
    for node in &mut undeclared.nodes {
        node.max_permission_ceiling = None;
    }
    let err_ceiling =
        patterns::validate_against_ceiling(&undeclared, &cfg, PermissionCeiling::Edit, true)
            .unwrap_err();
    assert!(
        err_ceiling.contains("exceeding authorized ceiling") && err_ceiling.contains("brain"),
        "{err_ceiling}"
    );

    let err_spawn =
        patterns::validate_against_ceiling(&hierarchy, &cfg, PermissionCeiling::Full, false)
            .unwrap_err();
    assert!(err_spawn.contains("can_spawn=true"), "{err_spawn}");

    // Generated proposal that widens a read-only node from `researcher` to `coder` relative to baseline.
    let mut widened = hierarchy.clone();
    widened
        .nodes
        .iter_mut()
        .find(|n| n.id == "research")
        .unwrap()
        .role = "coder".into();
    widened
        .nodes
        .iter_mut()
        .find(|n| n.id == "research")
        .unwrap()
        .max_permission_ceiling = Some("edit".into());
    let err_widened = patterns::validate_generated_proposal(
        &widened,
        Some(&hierarchy),
        &cfg,
        PermissionCeiling::Full,
        true,
    )
    .unwrap_err();
    assert!(
        err_widened.contains("widens permission ceiling"),
        "{err_widened}"
    );

    // Generated proposal that widens `can_spawn` on a non-spawning node relative to baseline.
    let mut spawned = hierarchy.clone();
    let build = spawned.nodes.iter_mut().find(|n| n.id == "build").unwrap();
    build.role = "brain".into();
    build.max_permission_ceiling = Some("full".into());
    let err_spawn_widen = patterns::validate_generated_proposal(
        &spawned,
        Some(&hierarchy),
        &cfg,
        PermissionCeiling::Full,
        true,
    )
    .unwrap_err();
    assert!(
        err_spawn_widen.contains("widens permission ceiling")
            || err_spawn_widen.contains("widens can_spawn"),
        "{err_spawn_widen}"
    );

    // Narrowing or keeping equal permissions relative to baseline succeeds.
    let mut narrowed = hierarchy.clone();
    let build = narrowed.nodes.iter_mut().find(|n| n.id == "build").unwrap();
    build.role = "reviewer".into();
    build.max_permission_ceiling = Some("deny".into());
    patterns::validate_generated_proposal(
        &narrowed,
        Some(&hierarchy),
        &cfg,
        PermissionCeiling::Full,
        true,
    )
    .expect("narrowing permissions relative to baseline must be allowed");
}

#[test]
fn shepherd_aligned_builtin_skills_are_wired_to_roles() {
    let skills = builtin_skills();
    let roles = builtin_roles();

    assert!(skills.contains_key("poimen-control"));
    assert!(skills.contains_key("poimen-events"));
    assert!(skills["poimen-control"].body.contains("POIMEN_ENV"));
    assert!(skills["poimen-events"].body.contains("poimen topic"));
    assert!(
        skills["poimen-events"]
            .body
            .contains("poimen_topic_publish")
    );
    assert!(skills["poimen-events"].body.contains("lease_generation"));
    assert!(skills["code-review"].body.contains("Correctness"));
    assert!(
        skills["poimen-orchestrate"]
            .body
            .contains("orchestrator-worker")
    );

    assert!(roles["brain"].skills.iter().any(|s| s == "poimen-control"));
    assert!(roles["brain"].skills.iter().any(|s| s == "poimen-events"));
    for role_name in [
        "coder",
        "tester",
        "reviewer",
        "researcher",
        "docs",
        "architect",
    ] {
        assert!(
            roles[role_name].skills.iter().any(|s| s == "poimen-events"),
            "role {role_name} should include poimen-events"
        );
    }
}
