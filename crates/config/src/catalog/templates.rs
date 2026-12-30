//! Typed starter graphs: the 10 Poimen A20/P28 templates plus the Shepherd-compatible
//! multi-agent topologies and specialized recipes. The original three ordered patterns remain
//! separate in `machines_patterns.rs`.
use poimen_domain::flow::{Edge, Flow, Input, Node, VERSION};
use std::collections::BTreeMap;

/// Built-in typed starter templates (validated at construction; every node has explicit
/// bounded attempts, timeouts, and permission ceilings).
pub fn starters() -> &'static BTreeMap<&'static str, Flow> {
    static TEMPLATES: std::sync::OnceLock<BTreeMap<&str, Flow>> = std::sync::OnceLock::new();
    TEMPLATES.get_or_init(build)
}

fn default_ceiling_for_role(role: &str) -> &'static str {
    match role {
        "brain" => "full",
        "coder" | "tester" | "docs" => "edit",
        "reviewer" | "auditor" | "researcher" | "architect" => "deny",
        _ => "edit",
    }
}

fn build() -> BTreeMap<&'static str, Flow> {
    let mut flows = BTreeMap::new();
    let mut add = |name: &'static str,
                   description: &str,
                   max_attempts: u32,
                   timeout_secs: u64,
                   steps: &[(&str, &str, &[&str])]| {
        let mut flow = Flow {
            version: VERSION,
            kind: None,
            coordinator: "plan".into(),
            description: Some(description.into()),
            summary: None,
            when_to_use: None,
            example: None,
            max_attempts: Some(max_attempts),
            timeout_secs: Some(timeout_secs),
            topics: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
        };
        for &(id, role, deps) in std::iter::once(&("plan", "brain", &[][..])).chain(steps) {
            let mut node = Node {
                max_attempts: Some(max_attempts),
                timeout_secs: Some(timeout_secs),
                max_permission_ceiling: Some(default_ceiling_for_role(role).into()),
                ..Node::simple(id, role, "json")
            };
            for &from in deps {
                node.inputs.push(Input {
                    name: from.into(),
                    format: "json".into(),
                });
                flow.edges.push(Edge {
                    from: from.into(),
                    to: id.into(),
                    input: from.into(),
                });
            }
            flow.nodes.push(node);
        }
        flow.validate()
            .unwrap_or_else(|e| panic!("built-in template {name} must be valid: {e}"));
        flows.insert(name, flow);
    };

    // --- Poimen A20 / P28 core 10 typed templates ---
    add(
        "coordinator-workers",
        "Central coordinator dispatches implementation and checks in parallel, then reviewer merges outcomes.",
        3,
        900,
        &[
            ("patch", "coder", &["plan"]),
            ("checks", "tester", &["plan"]),
            ("merge", "reviewer", &["patch", "checks"]),
        ],
    );
    add(
        "hierarchy",
        "Multi-tier command tree: coordinator delegates architecture and research before build and verification.",
        3,
        900,
        &[
            ("design", "architect", &["plan"]),
            ("research", "researcher", &["plan"]),
            ("build", "coder", &["design", "research"]),
            ("verify", "tester", &["build"]),
        ],
    );
    add(
        "blackboard",
        "Shared knowledge board where specialists post facts and constraints for synthesis and architecture decision.",
        3,
        900,
        &[
            ("facts", "researcher", &["plan"]),
            ("constraints", "auditor", &["plan"]),
            ("board", "docs", &["facts", "constraints"]),
            ("decision", "architect", &["board"]),
        ],
    );
    add(
        "proposal-selection",
        "Rival design proposals evaluated independently before the winning approach is implemented.",
        3,
        900,
        &[
            ("proposal-a", "architect", &["plan"]),
            ("proposal-b", "researcher", &["plan"]),
            ("select", "reviewer", &["proposal-a", "proposal-b"]),
            ("implement", "coder", &["select"]),
        ],
    );
    add(
        "iterative-review",
        "Draft, independent review, bounded revision, and final verification.",
        3,
        900,
        &[
            ("draft", "coder", &["plan"]),
            ("review", "reviewer", &["draft"]),
            ("revise", "coder", &["draft", "review"]),
            ("verify", "reviewer", &["revise"]),
        ],
    );
    add(
        "tests-first",
        "Red-green-verify workflow: failing test first, minimal fix, then regression verification.",
        3,
        900,
        &[
            ("red", "tester", &["plan"]),
            ("green", "coder", &["red"]),
            ("verify", "tester", &["green", "red"]),
        ],
    );
    add(
        "independent-tests",
        "Spec-only independent test suite paired with implementation, execution, and audit.",
        3,
        900,
        &[
            ("cases", "tester", &["plan"]),
            ("implementation", "coder", &["plan"]),
            ("run", "tester", &["cases", "implementation"]),
            ("audit", "auditor", &["run"]),
        ],
    );
    add(
        "mutation-testing",
        "Baseline test suite, targeted mutants, survivor analysis, and concise report.",
        3,
        900,
        &[
            ("baseline", "tester", &["plan"]),
            ("mutants", "coder", &["baseline"]),
            ("survivors", "tester", &["mutants", "baseline"]),
            ("report", "docs", &["survivors"]),
        ],
    );
    add(
        "module-coverage",
        "Split target into modules, run unit and integration suites in parallel, and review coverage.",
        3,
        900,
        &[
            ("modules", "architect", &["plan"]),
            ("unit", "tester", &["modules"]),
            ("integration", "tester", &["modules"]),
            ("coverage", "reviewer", &["unit", "integration"]),
        ],
    );
    add(
        "memory-debugging",
        "Reproduce memory issue, profile allocation/RSS sources, patch root cause, and re-measure.",
        3,
        900,
        &[
            ("reproduce", "tester", &["plan"]),
            ("profile", "researcher", &["reproduce"]),
            ("fix", "coder", &["profile"]),
            ("measure", "tester", &["fix", "reproduce"]),
        ],
    );

    // --- Shepherd (shepherd.rivaldito.com) multi-agent topologies & specialized recipes ---
    add(
        "orchestrator-worker",
        "Shepherd orchestrator-worker: central orchestrator fans out independent work to parallel workers and aggregates results.",
        3,
        900,
        &[
            ("worker-a", "coder", &["plan"]),
            ("worker-b", "coder", &["plan"]),
            ("aggregate", "reviewer", &["worker-a", "worker-b"]),
        ],
    );
    add(
        "hierarchical",
        "Shepherd hierarchical tree: director decomposes epics to managers, managers dispatch specialists, and outcomes roll back up.",
        3,
        900,
        &[
            ("manager-a", "architect", &["plan"]),
            ("manager-b", "reviewer", &["plan"]),
            ("specialist-a", "coder", &["manager-a"]),
            ("specialist-b", "tester", &["manager-b"]),
            ("rollup", "reviewer", &["specialist-a", "specialist-b"]),
        ],
    );
    add(
        "market",
        "Shepherd competitive market: requester posts ask, rival solvers submit bids, market-maker selects winner to implement.",
        3,
        900,
        &[
            ("ask", "docs", &["plan"]),
            ("solver-a", "architect", &["ask"]),
            ("solver-b", "researcher", &["ask"]),
            ("market-maker", "reviewer", &["ask", "solver-a", "solver-b"]),
            ("deliver", "coder", &["market-maker"]),
        ],
    );
    add(
        "reflection-loop",
        "Shepherd reflection loop: generator drafts solution, critic reviews against acceptance criteria, bounded refinement and approval.",
        3,
        900,
        &[
            ("generate", "coder", &["plan"]),
            ("critique", "reviewer", &["generate"]),
            ("refine", "coder", &["generate", "critique"]),
            ("approve", "reviewer", &["refine"]),
        ],
    );
    add(
        "tdd",
        "Shepherd strict TDD: write failing tests from spec, implement minimal passing code, and verify clean refactor.",
        3,
        900,
        &[
            ("spec-tests", "tester", &["plan"]),
            ("implement", "coder", &["spec-tests"]),
            ("refactor-review", "reviewer", &["implement", "spec-tests"]),
        ],
    );
    add(
        "agentcoder",
        "Shepherd AgentCoder: programmer and spec-only test designer work independently; executor runs real checks and returns raw errors.",
        4,
        900,
        &[
            ("programmer", "coder", &["plan"]),
            ("test-designer", "tester", &["plan"]),
            ("executor", "tester", &["programmer", "test-designer"]),
            ("fix-round", "coder", &["programmer", "executor"]),
            ("final-check", "tester", &["fix-round", "test-designer"]),
        ],
    );
    add(
        "planner-workers-reviewer",
        "Shepherd planner-workers-reviewer: planner splits modules, parallel workers write module tests, reviewer approves coverage.",
        3,
        900,
        &[
            ("split-modules", "architect", &["plan"]),
            ("module-a", "tester", &["split-modules"]),
            ("module-b", "tester", &["split-modules"]),
            ("review-coverage", "reviewer", &["module-a", "module-b"]),
        ],
    );
    add(
        "self-debug",
        "Shepherd self-debug: reproduce failure deterministically, isolate root cause from traces, apply minimal patch, and verify regression.",
        3,
        900,
        &[
            ("reproduce", "tester", &["plan"]),
            ("root-cause", "researcher", &["reproduce"]),
            ("patch", "coder", &["root-cause"]),
            ("regression-check", "tester", &["patch", "reproduce"]),
        ],
    );

    flows
}
