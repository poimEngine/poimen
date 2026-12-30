//! Validation of all 13 A20/P28 built-in templates plus the Shepherd-compatible
//! multi-agent patterns and skills, and rejection of generated plans requesting extra permissions.

use poimen_config::{
    Config, PermissionCeiling, builtin_patterns, builtin_roles, builtin_skills,
    builtin_typed_templates, patterns,
};
use std::path::Path;

const POIMEN_ORDERED_TEMPLATES: &[&str] = &["feature-flow", "bugfix-fast", "audit-hardening"];

const POIMEN_DAG_TEMPLATES: &[&str] = &[
    "coordinator-workers",
    "hierarchy",
    "blackboard-dag",
    "proposal-selection",
    "iterative-review",
    "tests-first",
    "independent-tests",
    "mutation-testing-dag",
    "module-coverage",
    "memory-debugging",
];

const SHEPHERD_REAL_V2_PATTERNS: &[&str] = &[
    "orchestrator-worker",
    "hierarchical",
    "blackboard",
    "market",
    "reflection-loop",
    "tdd",
    "agentcoder",
    "mutation-testing",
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
            + POIMEN_DAG_TEMPLATES.len()
            + SHEPHERD_REAL_V2_PATTERNS.len()
    );

    for name in POIMEN_DAG_TEMPLATES
        .iter()
        .chain(SHEPHERD_REAL_V2_PATTERNS.iter())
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

    // All 10 real Shepherd patterns must be Flow v2 with zero errors AND zero warnings,
    // per-agent personas, full guides, start node, and bounded max_messages on every topic.
    for name in SHEPHERD_REAL_V2_PATTERNS {
        let flow = typed.get(name).unwrap();
        assert_eq!(flow.version, 2, "real pattern {name} must be Flow v2");
        assert!(flow.kind.is_some(), "real pattern {name} must declare kind");
        assert!(
            flow.summary
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "real pattern {name} must declare summary"
        );
        assert!(
            flow.when_to_use
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "real pattern {name} must declare when_to_use"
        );
        assert!(
            flow.example
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            "real pattern {name} must declare example"
        );
        assert!(
            !flow.topics.is_empty(),
            "real pattern {name} must declare topics"
        );
        for t in &flow.topics {
            assert!(
                t.max_messages.is_some_and(|m| m >= 1),
                "real pattern {name} topic '{}' must bound max_messages",
                t.name
            );
        }
        assert!(
            flow.nodes.iter().any(|n| n.start),
            "real pattern {name} must mark at least one start node"
        );
        for node in &flow.nodes {
            assert!(
                node.persona
                    .as_deref()
                    .is_some_and(|p| p.trim().len() >= 20),
                "real pattern {name} node '{}' must have a persona",
                node.id
            );
        }
        let diags = patterns::validate_flow_with_config(flow, &cfg);
        assert!(
            diags.is_empty(),
            "real pattern {name} must have zero diagnostics (errors or warnings), got: {diags:?}"
        );
    }

    // All 10 legacy DAG templates remain v1 DAGs with honest names.
    for name in POIMEN_DAG_TEMPLATES {
        let flow = typed.get(name).unwrap();
        assert_eq!(flow.version, 1, "DAG template {name} must stay v1");
        assert!(flow.topics.is_empty());
        assert!(!flow.edges.is_empty());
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

#[test]
fn unified_pattern_resolution_precedence_and_role_vendor_bounds() {
    use poimen_config::patterns::{
        PatternScope, PatternTier, delete_pattern, resolve_all_patterns, resolve_pattern,
        save_pattern, starter_flow_for_kind, validate_flow_with_config,
    };
    use poimen_domain::flow::FlowKind;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;

    let root = std::env::temp_dir().join(format!(
        "poimen-pat-precedence-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cfg_root = root.join("config");
    let proj_cwd = root.join("project");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cfg_root)
        .unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&proj_cwd)
        .unwrap();

    // All 5 starter kinds produce valid v2 flows with 0 errors.
    let cfg = Config::default();
    for kind in [
        FlowKind::Dag,
        FlowKind::OrchestratorWorker,
        FlowKind::Hierarchical,
        FlowKind::Blackboard,
        FlowKind::Market,
    ] {
        let f = starter_flow_for_kind(kind, None);
        let diags = validate_flow_with_config(&f, &cfg);
        assert!(
            !diags.iter().any(|d| d.is_error()),
            "starter {kind:?} had errors: {diags:?}"
        );
    }

    // Precedence: built-in -> user shadows built-in -> project shadows user.
    let b = resolve_pattern(&cfg_root, &proj_cwd, "@blackboard").unwrap();
    assert_eq!(b.tier, PatternTier::Builtin);

    let mut user_flow = starter_flow_for_kind(FlowKind::Blackboard, Some("user override".into()));
    user_flow.summary = Some("user layer".into());
    save_pattern(
        &cfg_root,
        &proj_cwd,
        PatternScope::User,
        "blackboard",
        &user_flow,
        false,
    )
    .unwrap();
    let u = resolve_pattern(&cfg_root, &proj_cwd, "@blackboard").unwrap();
    assert_eq!(u.tier, PatternTier::User);
    assert_eq!(u.layers, vec![PatternTier::User, PatternTier::Builtin]);
    assert_eq!(u.flow.summary.as_deref(), Some("user layer"));

    let mut proj_flow =
        starter_flow_for_kind(FlowKind::Blackboard, Some("project override".into()));
    proj_flow.summary = Some("project layer".into());
    save_pattern(
        &cfg_root,
        &proj_cwd,
        PatternScope::Project,
        "blackboard",
        &proj_flow,
        false,
    )
    .unwrap();
    let p = resolve_pattern(&cfg_root, &proj_cwd, "blackboard").unwrap();
    assert_eq!(p.tier, PatternTier::Project);
    assert_eq!(
        p.layers,
        vec![
            PatternTier::Project,
            PatternTier::User,
            PatternTier::Builtin
        ]
    );
    assert_eq!(p.flow.summary.as_deref(), Some("project layer"));

    // Unified resolve_all_patterns returns the winning project tier for `blackboard`.
    let all = resolve_all_patterns(&cfg_root, &proj_cwd).unwrap();
    let bb = all.iter().find(|r| r.name == "blackboard").unwrap();
    assert_eq!(bb.tier, PatternTier::Project);

    // Deleting from project falls back to user; deleting built-in fails.
    delete_pattern(&cfg_root, &proj_cwd, PatternScope::Project, "blackboard").unwrap();
    let after_del = resolve_pattern(&cfg_root, &proj_cwd, "@blackboard").unwrap();
    assert_eq!(after_del.tier, PatternTier::User);
    assert!(delete_pattern(&cfg_root, &proj_cwd, PatternScope::Project, "tests-first").is_err());

    // Vendor validation within role limits: unknown vendor and out-of-policy vendor fail with field path.
    let mut bad_vendor = starter_flow_for_kind(FlowKind::OrchestratorWorker, None);
    bad_vendor.nodes[0].vendor = Some("nonexistent-vendor".into());
    let diags = validate_flow_with_config(&bad_vendor, &cfg);
    assert!(
        diags
            .iter()
            .any(|d| d.is_error() && d.path == "nodes[0].vendor" && d.code == "unknown_vendor"),
        "{diags:?}"
    );

    let _ = fs::remove_dir_all(&root);
}
