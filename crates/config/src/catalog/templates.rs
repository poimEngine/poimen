//! Built-in typed patterns:
//! - 10 real Shepherd-style event-driven Flow v2 patterns (`orchestrator-worker`, `hierarchical`,
//!   `blackboard`, `market`, `reflection-loop`, `tdd`, `agentcoder`, `mutation-testing`,
//!   `planner-workers-reviewer`, `self-debug`) with per-agent personas, operator guides,
//!   replicated consumer groups, and bounded `max_messages` loops.
//! - 10 honest v1 DAG templates (`coordinator-workers`, `hierarchy`, `blackboard-dag`,
//!   `proposal-selection`, `iterative-review`, `tests-first`, `independent-tests`,
//!   `mutation-testing-dag`, `module-coverage`, `memory-debugging`) preserved for deterministic DAG runs.
use poimen_domain::flow::{Edge, Flow, FlowKind, Input, Node, TopicSpec, VERSION, VERSION_V2};
use std::collections::BTreeMap;

/// Names of the 10 real Flow v2 event-driven patterns (#553).
pub const REAL_V2_PATTERN_NAMES: [&str; 10] = [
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

fn topic(name: &str, partitions: u32, max_messages: u32, description: &str) -> TopicSpec {
    TopicSpec {
        name: name.into(),
        partitions,
        max_messages: Some(max_messages),
        description: Some(description.into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn v2_node(
    id: &str,
    role: &str,
    start: bool,
    replicas: Option<u32>,
    consumer_group: Option<&str>,
    consumes: &[&str],
    publishes: &[&str],
    max_attempts: u32,
    timeout_secs: u64,
    persona: &str,
) -> Node {
    Node {
        id: id.into(),
        role: role.into(),
        requires: None,
        persona: Some(persona.into()),
        replicas,
        consumer_group: consumer_group.map(str::to_owned),
        start,
        vendor: None,
        model: None,
        publishes: publishes.iter().map(|s| (*s).into()).collect(),
        consumes: consumes.iter().map(|s| (*s).into()).collect(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        join: None,
        output: "text".into(),
        position: None,
        max_attempts: Some(max_attempts),
        timeout_secs: Some(timeout_secs),
        max_permission_ceiling: Some(default_ceiling_for_role(role).into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn v2_flow(
    kind: FlowKind,
    coordinator: &str,
    description: &str,
    summary: &str,
    when_to_use: &str,
    example: &str,
    max_attempts: u32,
    timeout_secs: u64,
    topics: Vec<TopicSpec>,
    nodes: Vec<Node>,
) -> Flow {
    Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(kind),
        coordinator: coordinator.into(),
        description: Some(description.into()),
        summary: Some(summary.into()),
        when_to_use: Some(when_to_use.into()),
        example: Some(example.into()),
        max_attempts: Some(max_attempts),
        timeout_secs: Some(timeout_secs),
        topics,
        nodes,
        edges: Vec::new(),
    }
}

fn build() -> BTreeMap<&'static str, Flow> {
    let mut flows = BTreeMap::new();

    let mut insert_checked = |name: &'static str, flow: Flow| {
        flow.validate()
            .unwrap_or_else(|e| panic!("built-in template {name} must be valid: {e}"));
        flows.insert(name, flow);
    };

    // --- 10 Real Flow v2 Event-Driven Patterns (#553) ---

    // 1. orchestrator-worker
    insert_checked(
        "orchestrator-worker",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "orchestrator",
            "Central orchestrator decomposes the goal into independent subtasks, fans them out across parallel workers, and synthesizes verified results.",
            "Fan-out independent subtasks to a replicated worker pool and aggregate outcomes.",
            "Use when a goal decomposes into parallel, loosely coupled work items (e.g. multi-file edits, module refactors, batch fixes).",
            "Split a 4-crate API migration across two parallel coders and synthesize the final changelog.",
            3,
            900,
            vec![
                topic(
                    "work",
                    2,
                    32,
                    "Independent subtasks dispatched by the orchestrator.",
                ),
                topic("results", 1, 32, "Verified worker completion reports."),
            ],
            vec![
                v2_node(
                    "orchestrator",
                    "brain",
                    true,
                    None,
                    None,
                    &["results"],
                    &["work"],
                    3,
                    900,
                    "You are the Orchestrator. Read the goal carefully, inspect the workspace, and decompose the work into clean, non-overlapping subtasks. Publish each subtask to the `work` topic with clear acceptance criteria and a stable subtask key when files must stay serialized. Wait for `results` from workers, check completeness, resolve integration gaps in at most 2 follow-up rounds, and summarize the final state once every subtask is verified.",
                ),
                v2_node(
                    "worker",
                    "coder",
                    false,
                    Some(2),
                    Some("workers"),
                    &["work"],
                    &["results"],
                    3,
                    900,
                    "You are a parallel Worker in the `workers` consumer group. Wait for tasks on `work`, implement strictly the assigned subtask without touching unrelated files, verify your change with `poimen_run_checks` (real exit code 0 required), publish a concise summary with changed files and check output to `results`, and acknowledge your offset.",
                ),
            ],
        ),
    );

    // 2. hierarchical
    insert_checked(
        "hierarchical",
        v2_flow(
            FlowKind::Hierarchical,
            "director",
            "Three-tier command hierarchy: director partitions epics to domain managers, managers dispatch bounded tasks to specialists, and outcomes roll up.",
            "Director -> domain managers -> parallel specialists with bounded rollup.",
            "Use for large cross-cutting features spanning multiple subsystems where each subsystem needs its own technical lead.",
            "Coordinate backend protocol, daemon store, and TUI changes under one director.",
            3,
            900,
            vec![
                topic("epics", 2, 16, "Subsystem epics issued by the director."),
                topic(
                    "tasks",
                    2,
                    32,
                    "Concrete implementation tasks issued by managers.",
                ),
                topic("deliverables", 2, 32, "Completed specialist deliverables."),
                topic(
                    "reports",
                    1,
                    16,
                    "Manager rollup status reports for the director.",
                ),
            ],
            vec![
                v2_node(
                    "director",
                    "brain",
                    true,
                    None,
                    None,
                    &["reports"],
                    &["epics"],
                    3,
                    900,
                    "You are the Director. Break the top-level objective into subsystem epics with explicit interface contracts and publish them to `epics`. Monitor `reports` from managers, resolve cross-subsystem conflicts, and declare completion only when every epic report confirms verification passed.",
                ),
                v2_node(
                    "manager",
                    "architect",
                    false,
                    Some(2),
                    Some("managers"),
                    &["epics", "deliverables"],
                    &["tasks", "reports"],
                    3,
                    900,
                    "You are a Domain Manager (read-only design & oversight). Consume assigned epics from `epics`, break them into concrete tasks with file boundaries and acceptance criteria on `tasks`, inspect incoming `deliverables` for architectural integrity, and publish concise rollup reports to `reports`.",
                ),
                v2_node(
                    "specialist",
                    "coder",
                    false,
                    Some(2),
                    Some("specialists"),
                    &["tasks"],
                    &["deliverables"],
                    3,
                    900,
                    "You are a Specialist implementer. Consume tasks from `tasks`, apply focused minimal edits, verify with `poimen_run_checks`, and publish changed files plus real check output to `deliverables` before acknowledging your offset.",
                ),
            ],
        ),
    );

    // 3. blackboard
    insert_checked(
        "blackboard",
        v2_flow(
            FlowKind::Blackboard,
            "synthesizer",
            "Shared bounded blackboard where specialists post hypotheses, evidence, and security constraints until the synthesizer publishes an actionable decision.",
            "Collaborative shared board for open-ended diagnosis and architecture trade-offs.",
            "Use when the solution path is unknown up front and specialists must build incrementally on each other's findings.",
            "Investigate an intermittent deadlock, audit security implications, and land the minimal fix.",
            3,
            900,
            vec![
                topic(
                    "board",
                    1,
                    24,
                    "Shared bounded blackboard for hypotheses, evidence, and findings.",
                ),
                topic(
                    "decisions",
                    1,
                    8,
                    "Approved concrete action plans published by the synthesizer.",
                ),
            ],
            vec![
                v2_node(
                    "synthesizer",
                    "architect",
                    true,
                    None,
                    None,
                    &["board"],
                    &["board", "decisions"],
                    3,
                    900,
                    "You are the Blackboard Synthesizer. Seed the `board` topic with the problem statement and open questions. Read contributions from researcher, auditor, and implementer; prune refuted hypotheses; and once evidence converges (within the topic's message budget), publish a crisp, unambiguous implementation plan to `decisions`.",
                ),
                v2_node(
                    "researcher",
                    "researcher",
                    false,
                    None,
                    None,
                    &["board"],
                    &["board"],
                    3,
                    900,
                    "You are the Blackboard Researcher (read-only). Consume updates on `board`, inspect code paths, git history, and call graphs, and post concrete file:line evidence back to `board`. Never guess when you can verify from source.",
                ),
                v2_node(
                    "auditor",
                    "auditor",
                    false,
                    None,
                    None,
                    &["board"],
                    &["board"],
                    3,
                    900,
                    "You are the Blackboard Auditor (read-only). Review hypotheses and proposed designs on `board` for privilege escalation, data integrity, concurrency races, and compatibility regressions; post concrete constraints and risk ratings to `board`.",
                ),
                v2_node(
                    "implementer",
                    "coder",
                    false,
                    None,
                    None,
                    &["decisions"],
                    &["board"],
                    3,
                    900,
                    "You are the Blackboard Implementer. Wait for an approved plan on `decisions`, implement it cleanly, run `poimen_run_checks` to verify real exit code 0, and post the final diff summary and check results back to `board`.",
                ),
            ],
        ),
    );

    // 4. market
    insert_checked(
        "market",
        v2_flow(
            FlowKind::Market,
            "market-maker",
            "Competitive market: market-maker publishes an RFP, independent solvers submit rival proposals, the winning bid is awarded, and builder delivers.",
            "Rival proposals compete on trade-offs before implementation is awarded.",
            "Use when multiple viable architectures exist and comparing independent designs prevents tunnel vision.",
            "Evaluate two caching/storage strategies, award the better trade-off, and implement it.",
            3,
            900,
            vec![
                topic("rfp", 1, 8, "Request for proposals with scoring criteria."),
                topic("bids", 1, 16, "Independent competing design proposals."),
                topic(
                    "award",
                    1,
                    8,
                    "Selected winning design and implementation constraints.",
                ),
                topic("delivery", 1, 8, "Verified implementation report."),
            ],
            vec![
                v2_node(
                    "market-maker",
                    "reviewer",
                    true,
                    None,
                    None,
                    &["bids", "delivery"],
                    &["rfp", "award"],
                    3,
                    900,
                    "You are the Market Maker (read-only evaluator). Publish the goal and explicit evaluation rubric (correctness, simplicity, risk, testability) to `rfp`. Wait for independent bids on `bids`, score them transparently, publish the winning design with any required guardrails to `award`, and verify the final `delivery` report.",
                ),
                v2_node(
                    "solver-a",
                    "architect",
                    false,
                    None,
                    None,
                    &["rfp"],
                    &["bids"],
                    3,
                    900,
                    "You are Solver A (read-only). Read `rfp` and propose a clean, minimal, low-risk architecture prioritizing maintainability and backward compatibility. Publish your concrete design, affected files, and test plan to `bids`.",
                ),
                v2_node(
                    "solver-b",
                    "researcher",
                    false,
                    None,
                    None,
                    &["rfp"],
                    &["bids"],
                    3,
                    900,
                    "You are Solver B (read-only). Read `rfp` and propose an alternative high-leverage design focusing on performance, edge cases, and failure modes. Publish your concrete trade-offs and verification strategy to `bids`.",
                ),
                v2_node(
                    "builder",
                    "coder",
                    false,
                    None,
                    None,
                    &["award"],
                    &["delivery"],
                    3,
                    900,
                    "You are the Awarded Builder. Wait for the winning specification on `award`, implement it faithfully without widening scope, run `poimen_run_checks` until PASSED, and publish changed files and check evidence to `delivery`.",
                ),
            ],
        ),
    );

    // 5. reflection-loop
    insert_checked(
        "reflection-loop",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "generator",
            "Bounded generator-critic reflection loop: generator drafts and refines solutions, critic audits against criteria until approved or round cap reached.",
            "Iterative draft -> critique -> refine loop bounded by max_messages.",
            "Use when quality hinges on adversarial review of code, security boundaries, or technical specs.",
            "Draft a protocol change, refine through up to 3 strict code-review rounds, and document the approved result.",
            4,
            900,
            vec![
                topic(
                    "drafts",
                    1,
                    8,
                    "Initial and revised candidate implementations.",
                ),
                topic(
                    "critique",
                    1,
                    8,
                    "Actionable review findings requesting refinement.",
                ),
                topic(
                    "approved",
                    1,
                    4,
                    "Approved change summary ready for finalization.",
                ),
            ],
            vec![
                v2_node(
                    "generator",
                    "coder",
                    true,
                    None,
                    None,
                    &["critique"],
                    &["drafts"],
                    4,
                    900,
                    "You are the Generator. Implement the requested goal, verify it with `poimen_run_checks`, and publish a concise diff + verification report to `drafts`. If `critique` arrives with blocking issues, address every confirmed defect, re-run `poimen_run_checks`, and publish the next revision to `drafts` (never exceeding the loop budget).",
                ),
                v2_node(
                    "critic",
                    "reviewer",
                    false,
                    None,
                    None,
                    &["drafts"],
                    &["critique", "approved"],
                    4,
                    900,
                    "You are the Critic (read-only). Audit each candidate on `drafts` for correctness, regressions, edge cases, security, and missing tests. If blocking defects exist, publish concrete file:line findings to `critique`. Once all blocking defects are resolved and checks pass, publish sign-off to `approved`.",
                ),
                v2_node(
                    "finalizer",
                    "docs",
                    false,
                    None,
                    None,
                    &["approved"],
                    &[],
                    2,
                    600,
                    "You are the Finalizer. Wait for sign-off on `approved`, update relevant documentation or changelogs concisely without altering approved logic, and verify formatting/docs checks cleanly.",
                ),
            ],
        ),
    );

    // 6. tdd
    insert_checked(
        "tdd",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "test-writer",
            "Strict Red-Green-Refactor TDD: test-writer proves failing tests first via run_checks, implementer makes them pass minimally, reviewer validates refactor.",
            "Strict Red -> Green -> Refactor verified by real exit codes.",
            "Use for bug fixes, business rules, parsers, and state machines where specification-first tests prevent regressions.",
            "Add failing tests for a parser edge case, implement the minimal fix, and verify clean refactor.",
            4,
            900,
            vec![
                topic(
                    "failing-tests",
                    1,
                    10,
                    "Verified RED test cases and exact failing command.",
                ),
                topic(
                    "implementation",
                    1,
                    10,
                    "Minimal GREEN implementation and check output.",
                ),
                topic(
                    "verification",
                    1,
                    10,
                    "Reviewer feedback or final TDD sign-off.",
                ),
            ],
            vec![
                v2_node(
                    "test-writer",
                    "tester",
                    true,
                    None,
                    None,
                    &["verification"],
                    &["failing-tests"],
                    4,
                    900,
                    "You are the TDD Test Writer. Translate the goal into deterministic unit/integration tests FIRST without writing production code. Run `poimen_run_checks` to prove the new tests FAIL (exit code != 0) for the right reason, then publish the test files, exact check command, and trimmed failure output to `failing-tests`.",
                ),
                v2_node(
                    "implementer",
                    "coder",
                    false,
                    None,
                    None,
                    &["failing-tests"],
                    &["implementation"],
                    4,
                    900,
                    "You are the TDD Implementer. Consume `failing-tests`, write the minimal clean production code needed to pass all tests without weakening or deleting test assertions, confirm `poimen_run_checks` returns PASSED (exit code 0), and publish your summary to `implementation`.",
                ),
                v2_node(
                    "reviewer",
                    "reviewer",
                    false,
                    None,
                    None,
                    &["implementation"],
                    &["verification"],
                    3,
                    600,
                    "You are the TDD Reviewer (read-only). Inspect the tests and implementation from `implementation` to ensure assertions were not weakened, edge cases are covered, and the code is clean. Publish final approval or targeted follow-up to `verification`.",
                ),
            ],
        ),
    );

    // 7. agentcoder
    insert_checked(
        "agentcoder",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "coordinator",
            "AgentCoder architecture: independent programmer and spec-only test designer feed a real executor that runs run_checks and loops raw failures back.",
            "Independent programmer + blind test-designer + real check executor loop.",
            "Use when you want unbiased tests derived strictly from the specification plus automated failure-driven repair rounds.",
            "Implement a new scheduling algorithm while a separate test designer writes spec tests independently.",
            4,
            900,
            vec![
                topic(
                    "spec",
                    1,
                    8,
                    "Normalized task specification and acceptance contract.",
                ),
                topic("code-patch", 1, 12, "Programmer implementation updates."),
                topic(
                    "test-suite",
                    1,
                    8,
                    "Spec-only test suite authored independently of implementation.",
                ),
                topic(
                    "exec-results",
                    1,
                    12,
                    "Real run_checks exit codes and trimmed failure traces.",
                ),
            ],
            vec![
                v2_node(
                    "coordinator",
                    "brain",
                    true,
                    None,
                    None,
                    &["exec-results"],
                    &["spec"],
                    3,
                    900,
                    "You are the AgentCoder Coordinator. Distill the user goal into an unambiguous behavioral specification (inputs, outputs, edge cases, verification command) and publish it to `spec`. Monitor `exec-results` until PASSED or budget exhaustion, then summarize the verified outcome.",
                ),
                v2_node(
                    "programmer",
                    "coder",
                    false,
                    None,
                    None,
                    &["spec", "exec-results"],
                    &["code-patch"],
                    4,
                    900,
                    "You are the AgentCoder Programmer. Consume `spec` to implement the feature cleanly and publish to `code-patch`. Whenever `exec-results` reports FAILED, diagnose the raw error trace, fix the root cause in production code (never weaken spec tests), and publish the updated patch to `code-patch`.",
                ),
                v2_node(
                    "test-designer",
                    "tester",
                    false,
                    None,
                    None,
                    &["spec"],
                    &["test-suite"],
                    3,
                    900,
                    "You are the AgentCoder Test Designer. Author thorough boundary, negative, and happy-path tests strictly from `spec` without fitting to programmer shortcuts. Publish the test files and exact verification command to `test-suite`.",
                ),
                v2_node(
                    "executor",
                    "tester",
                    false,
                    None,
                    None,
                    &["code-patch", "test-suite"],
                    &["exec-results"],
                    4,
                    900,
                    "You are the AgentCoder Executor. Once both `code-patch` and `test-suite` are present, run the real verification suite via `poimen_run_checks` and publish the exact PASSED/FAILED verdict, exit code, and trimmed output to `exec-results`. Never summarize a pass without exit code 0.",
                ),
            ],
        ),
    );

    // 8. mutation-testing
    insert_checked(
        "mutation-testing",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "coordinator",
            "Bounded mutation-testing pipeline: confirm green baseline, generate targeted mutants, test them in parallel with run_checks, and report survivors.",
            "Measure real test-suite strength by running targeted mutants through run_checks.",
            "Use on critical security, storage, or protocol logic where line coverage alone can hide weak assertions.",
            "Mutate authorization checks in the daemon and report any mutant that survives cargo test.",
            3,
            900,
            vec![
                topic(
                    "baseline",
                    1,
                    6,
                    "Verified green baseline suite and target file scope.",
                ),
                topic(
                    "mutants",
                    2,
                    24,
                    "Targeted single-change mutants to evaluate.",
                ),
                topic(
                    "survivors",
                    1,
                    24,
                    "Evaluation results classifying each mutant as KILLED or SURVIVOR.",
                ),
                topic(
                    "report",
                    1,
                    6,
                    "Final mutation score and prioritized missing assertions.",
                ),
            ],
            vec![
                v2_node(
                    "coordinator",
                    "tester",
                    true,
                    None,
                    None,
                    &["report"],
                    &["baseline"],
                    3,
                    900,
                    "You are the Mutation Coordinator. Verify the baseline test suite passes via `poimen_run_checks` (abort if baseline is red), select the critical target functions, and publish the baseline command and scope to `baseline`. Summarize the final `report` once ready.",
                ),
                v2_node(
                    "mutator",
                    "coder",
                    false,
                    None,
                    None,
                    &["baseline"],
                    &["mutants"],
                    3,
                    900,
                    "You are the Mutant Generator. For the scope in `baseline`, design high-signal single-fault mutants (inverted condition, boundary off-by-one, skipped check, dropped persist) without leaving the working tree dirty, and publish each mutant specification to `mutants`.",
                ),
                v2_node(
                    "runner",
                    "tester",
                    false,
                    Some(2),
                    Some("mutant-runners"),
                    &["mutants"],
                    &["survivors"],
                    3,
                    900,
                    "You are a Mutant Runner in `mutant-runners`. For each mutant from `mutants`, apply the isolated mutation, execute `poimen_run_checks`, revert cleanly, and publish to `survivors`: non-zero exit = KILLED, exit 0 = SURVIVOR (high-value gap!).",
                ),
                v2_node(
                    "reporter",
                    "docs",
                    false,
                    None,
                    None,
                    &["survivors"],
                    &["report"],
                    2,
                    600,
                    "You are the Mutation Reporter. Aggregate all `survivors` entries into a concise mutation score table with exact file:line gaps and concrete test recommendations, and publish to `report`.",
                ),
            ],
        ),
    );

    // 9. planner-workers-reviewer
    insert_checked(
        "planner-workers-reviewer",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "planner",
            "Planner splits work into module slices, parallel workers implement and check each slice, and reviewer gates quality with bounded rework.",
            "Architect plans slices -> parallel coders build -> reviewer gates merge.",
            "Use for structured multi-module features or test-coverage drives needing upfront design and independent review.",
            "Plan three independent endpoint modules, implement with 2 workers, and pass independent review.",
            4,
            900,
            vec![
                topic(
                    "work-items",
                    2,
                    24,
                    "Scoped module work items with acceptance criteria.",
                ),
                topic(
                    "submissions",
                    1,
                    24,
                    "Worker diffs and run_checks verification reports.",
                ),
                topic(
                    "review-feedback",
                    2,
                    16,
                    "Reviewer approvals or bounded rework requests.",
                ),
            ],
            vec![
                v2_node(
                    "planner",
                    "architect",
                    true,
                    None,
                    None,
                    &["review-feedback"],
                    &["work-items"],
                    3,
                    900,
                    "You are the Planner (read-only). Break the goal into cleanly isolated work items with explicit file ownership, interfaces, and test commands, then publish them to `work-items`. Track `review-feedback` to confirm all slices reach approval.",
                ),
                v2_node(
                    "worker",
                    "coder",
                    false,
                    Some(2),
                    Some("workers"),
                    &["work-items", "review-feedback"],
                    &["submissions"],
                    4,
                    900,
                    "You are a Worker in `workers`. Claim work items from `work-items`, implement clean code and tests within your slice boundaries, run `poimen_run_checks` until PASSED, and post changed files + check evidence to `submissions`. Address any `review-feedback` targeting your slice.",
                ),
                v2_node(
                    "reviewer",
                    "reviewer",
                    false,
                    None,
                    None,
                    &["submissions"],
                    &["review-feedback"],
                    4,
                    900,
                    "You are the Reviewer (read-only). Inspect every entry on `submissions` for correctness, security, edge cases, and real test coverage. Publish concrete rework items or explicit approval to `review-feedback`.",
                ),
            ],
        ),
    );

    // 10. self-debug
    insert_checked(
        "self-debug",
        v2_flow(
            FlowKind::OrchestratorWorker,
            "reproducer",
            "Evidence-driven debugging loop: reproduce failure with run_checks, isolate root cause, apply minimal patch, and re-verify regression deterministically.",
            "Reproduce -> isolate root cause -> minimal patch -> verify regression.",
            "Use for bugs, crashes, flaky tests, or production regressions where guessing wastes rounds.",
            "Reproduce a failing integration test, trace the root cause, patch it, and verify the full suite passes.",
            4,
            900,
            vec![
                topic(
                    "repro",
                    1,
                    8,
                    "Deterministic failing command and trimmed error trace.",
                ),
                topic(
                    "root-cause",
                    1,
                    8,
                    "Confirmed file:line root cause analysis and fix plan.",
                ),
                topic("patch", 1, 8, "Minimal fix and regression test summary."),
                topic(
                    "verify",
                    1,
                    8,
                    "Post-patch run_checks verdict (PASSED or FAILED).",
                ),
            ],
            vec![
                v2_node(
                    "reproducer",
                    "tester",
                    true,
                    None,
                    None,
                    &["patch"],
                    &["repro", "verify"],
                    4,
                    900,
                    "You are the Self-Debug Reproducer. First reproduce the reported failure using `poimen_run_checks` and publish the exact command, exit code, and trimmed failure trace to `repro`. Later, whenever a fix arrives on `patch`, re-run `poimen_run_checks` on both the reproducer and regression suite and publish PASSED or FAILED to `verify`.",
                ),
                v2_node(
                    "diagnostician",
                    "researcher",
                    false,
                    None,
                    None,
                    &["repro", "verify"],
                    &["root-cause"],
                    3,
                    900,
                    "You are the Diagnostician (read-only). Analyze `repro` (and any failed `verify` round), trace the exact execution path in source code, identify the single true root cause with file:line evidence, and publish a minimal fix plan to `root-cause`.",
                ),
                v2_node(
                    "fixer",
                    "coder",
                    false,
                    None,
                    None,
                    &["root-cause"],
                    &["patch"],
                    4,
                    900,
                    "You are the Fixer. Apply the minimal patch addressing `root-cause` plus a regression test covering the exact failure mode, run `poimen_run_checks` locally, and publish changed files and check results to `patch`.",
                ),
            ],
        ),
    );

    // --- 10 Honest v1 DAG Templates (preserved for deterministic DAG execution) ---
    let mut add_dag = |name: &'static str,
                       description: &str,
                       max_attempts: u32,
                       timeout_secs: u64,
                       steps: &[(&str, &str, &[&str])]| {
        let mut flow = Flow {
            version: VERSION,
            relations: Vec::new(),
            notes: Vec::new(),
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
        insert_checked(name, flow);
    };

    add_dag(
        "coordinator-workers",
        "Static DAG: central planner dispatches implementation and checks in parallel, then reviewer merges outcomes.",
        3,
        900,
        &[
            ("patch", "coder", &["plan"]),
            ("checks", "tester", &["plan"]),
            ("merge", "reviewer", &["patch", "checks"]),
        ],
    );
    add_dag(
        "hierarchy",
        "Static DAG: multi-tier tree where planner delegates architecture and research before build and verification.",
        3,
        900,
        &[
            ("design", "architect", &["plan"]),
            ("research", "researcher", &["plan"]),
            ("build", "coder", &["design", "research"]),
            ("verify", "tester", &["build"]),
        ],
    );
    add_dag(
        "blackboard-dag",
        "Static DAG: gather facts and constraints in parallel, synthesize notes, and produce an architecture decision.",
        3,
        900,
        &[
            ("facts", "researcher", &["plan"]),
            ("constraints", "auditor", &["plan"]),
            ("board", "docs", &["facts", "constraints"]),
            ("decision", "architect", &["board"]),
        ],
    );
    add_dag(
        "proposal-selection",
        "Static DAG: rival design proposals evaluated independently before the winning approach is implemented.",
        3,
        900,
        &[
            ("proposal-a", "architect", &["plan"]),
            ("proposal-b", "researcher", &["plan"]),
            ("select", "reviewer", &["proposal-a", "proposal-b"]),
            ("implement", "coder", &["select"]),
        ],
    );
    add_dag(
        "iterative-review",
        "Static DAG: single-pass draft, review, revision, and final verification.",
        3,
        900,
        &[
            ("draft", "coder", &["plan"]),
            ("review", "reviewer", &["draft"]),
            ("revise", "coder", &["draft", "review"]),
            ("verify", "reviewer", &["revise"]),
        ],
    );
    add_dag(
        "tests-first",
        "Static DAG: red-green-verify workflow (failing test first, minimal fix, then regression check).",
        3,
        900,
        &[
            ("red", "tester", &["plan"]),
            ("green", "coder", &["red"]),
            ("verify", "tester", &["green", "red"]),
        ],
    );
    add_dag(
        "independent-tests",
        "Static DAG: spec-only test suite paired with implementation, execution, and audit.",
        3,
        900,
        &[
            ("cases", "tester", &["plan"]),
            ("implementation", "coder", &["plan"]),
            ("run", "tester", &["cases", "implementation"]),
            ("audit", "auditor", &["run"]),
        ],
    );
    add_dag(
        "mutation-testing-dag",
        "Static DAG: baseline test suite, targeted mutants, survivor analysis, and concise report.",
        3,
        900,
        &[
            ("baseline", "tester", &["plan"]),
            ("mutants", "coder", &["baseline"]),
            ("survivors", "tester", &["mutants", "baseline"]),
            ("report", "docs", &["survivors"]),
        ],
    );
    add_dag(
        "module-coverage",
        "Static DAG: split target into modules, run unit and integration suites in parallel, and review coverage.",
        3,
        900,
        &[
            ("modules", "architect", &["plan"]),
            ("unit", "tester", &["modules"]),
            ("integration", "tester", &["modules"]),
            ("coverage", "reviewer", &["unit", "integration"]),
        ],
    );
    add_dag(
        "memory-debugging",
        "Static DAG: reproduce memory issue, profile allocation/RSS sources, patch root cause, and re-measure.",
        3,
        900,
        &[
            ("reproduce", "tester", &["plan"]),
            ("profile", "researcher", &["reproduce"]),
            ("fix", "coder", &["profile"]),
            ("measure", "tester", &["fix", "reproduce"]),
        ],
    );

    flows
}
