//! Typed starter graphs. The original three ordered patterns remain separate.
use poimen_domain::flow::{Edge, Flow, Input, Node, VERSION};
use std::collections::BTreeMap;

pub(super) fn starters() -> &'static BTreeMap<&'static str, Flow> {
    static TEMPLATES: std::sync::OnceLock<BTreeMap<&str, Flow>> = std::sync::OnceLock::new();
    TEMPLATES.get_or_init(build)
}

fn build() -> BTreeMap<&'static str, Flow> {
    let mut flows = BTreeMap::new();
    let mut add = |name, steps: &[(&str, &str, &[&str])]| {
        let mut flow = Flow {
            version: VERSION,
            coordinator: "plan".into(),
            nodes: Vec::new(),
            edges: Vec::new(),
        };
        for &(id, role, deps) in std::iter::once(&("plan", "brain", &[][..])).chain(steps) {
            let mut node = Node {
                id: id.into(),
                role: role.into(),
                inputs: Vec::new(),
                output: "json".into(),
                position: None,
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
        flows.insert(name, flow);
    };
    add(
        "coordinator-workers",
        &[
            ("patch", "coder", &["plan"]),
            ("checks", "tester", &["plan"]),
            ("merge", "reviewer", &["patch", "checks"]),
        ],
    );
    add(
        "hierarchy",
        &[
            ("design", "architect", &["plan"]),
            ("research", "researcher", &["plan"]),
            ("build", "coder", &["design", "research"]),
            ("verify", "tester", &["build"]),
        ],
    );
    add(
        "blackboard",
        &[
            ("facts", "researcher", &["plan"]),
            ("constraints", "auditor", &["plan"]),
            ("board", "docs", &["facts", "constraints"]),
            ("decision", "architect", &["board"]),
        ],
    );
    add(
        "proposal-selection",
        &[
            ("proposal-a", "architect", &["plan"]),
            ("proposal-b", "researcher", &["plan"]),
            ("select", "reviewer", &["proposal-a", "proposal-b"]),
            ("implement", "coder", &["select"]),
        ],
    );
    add(
        "iterative-review",
        &[
            ("draft", "coder", &["plan"]),
            ("review", "reviewer", &["draft"]),
            ("revise", "coder", &["draft", "review"]),
            ("verify", "reviewer", &["revise"]),
        ],
    );
    add(
        "tests-first",
        &[
            ("red", "tester", &["plan"]),
            ("green", "coder", &["red"]),
            ("verify", "tester", &["green", "red"]),
        ],
    );
    add(
        "independent-tests",
        &[
            ("cases", "tester", &["plan"]),
            ("implementation", "coder", &["plan"]),
            ("run", "tester", &["cases", "implementation"]),
            ("audit", "auditor", &["run"]),
        ],
    );
    add(
        "mutation-testing",
        &[
            ("baseline", "tester", &["plan"]),
            ("mutants", "coder", &["baseline"]),
            ("survivors", "tester", &["mutants", "baseline"]),
            ("report", "docs", &["survivors"]),
        ],
    );
    add(
        "module-coverage",
        &[
            ("modules", "architect", &["plan"]),
            ("unit", "tester", &["modules"]),
            ("integration", "tester", &["modules"]),
            ("coverage", "reviewer", &["unit", "integration"]),
        ],
    );
    add(
        "memory-debugging",
        &[
            ("reproduce", "tester", &["plan"]),
            ("profile", "researcher", &["reproduce"]),
            ("fix", "coder", &["profile"]),
            ("measure", "tester", &["fix", "reproduce"]),
        ],
    );
    flows
}
