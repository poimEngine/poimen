use poimen_config::{Config, catalog::builtin_typed_templates, patterns::*};
use poimen_domain::flow::*;
use std::collections::BTreeMap;
use std::path::Path;

fn example() -> Flow {
    parse_toml(include_str!(
        "../../../tests/fixtures/flows/relationships-v3.toml"
    ))
    .unwrap()
}

fn diagnostic(f: &Flow, code: &str, path: &str) {
    let ds = f.diagnostics();
    assert!(
        ds.iter()
            .any(|d| d.is_error() && d.code == code && d.path == path),
        "{ds:?}"
    );
    assert!(f.compile_relationships().is_err());
}

#[test]
fn branched_plan_matches_event_producer_and_port_and_excludes_annotations() {
    let mut f = example();
    let plan = f.compile_relationships().unwrap();
    assert_eq!(plan.activation.len(), 4);
    assert!(!plan.activation.contains_key("handover"));
    let root = &plan.activation["lead"];
    assert!(root.eligible(RelationshipEvent::RunStarted, &BTreeMap::new()));
    assert!(!root.eligible(RelationshipEvent::ChildReported, &BTreeMap::new()));
    assert_eq!(plan.reports["coder"].owner, "lead");
    let Activation::Inputs(assignment) = &plan.activation["coder"] else {
        panic!()
    };
    assert_eq!(assignment["task"].event, DeliveryEvent::TaskAssigned);
    assert_eq!(assignment["task"].source.port, "brief");

    let review = &plan.activation["review"];
    let Activation::Inputs(all) = review else {
        panic!()
    };
    assert_eq!(all["patch"].source.channel, Channel::Artifact);
    assert_eq!(all["checks"].source.channel, Channel::Structured);
    let patch = BTreeMap::from([("patch".to_string(), all["patch"].clone())]);
    assert!(!review.eligible(RelationshipEvent::InputDelivered, &patch));
    assert!(review.eligible(RelationshipEvent::InputDelivered, all));
    let mut wrong = all.clone();
    wrong.get_mut("patch").unwrap().source.node = "tester".into();
    assert!(!review.eligible(RelationshipEvent::InputDelivered, &wrong));
    assert!(!review.eligible(RelationshipEvent::ConsultationReplied, all));

    f.nodes.reverse();
    f.relations.reverse();
    f.notes.clear();
    assert_eq!(plan, f.compile_relationships().unwrap());
    f.nodes.iter_mut().find(|n| n.id == "review").unwrap().join = Some(Join::Selected {
        input: "patch".into(),
    });
    let selected = f.compile_relationships().unwrap();
    assert!(selected.activation["review"].eligible(RelationshipEvent::InputDelivered, &patch));
    let checks_only = BTreeMap::from([("checks".to_string(), all["checks"].clone())]);
    assert!(
        !selected.activation["review"].eligible(RelationshipEvent::InputDelivered, &checks_only)
    );
}

#[test]
fn consultation_has_a_finite_deadline_and_iteration_limit() {
    let mut f = example();
    let plan = f.compile_relationships().unwrap();
    let ch = &plan.consultations[0];
    assert_eq!(
        (&ch.request.node[..], &ch.reply.node[..], ch.timeout_secs),
        ("coder", "tester", 30)
    );
    let first = ch.next_iteration(0).unwrap();
    let second = ch.next_iteration(first).unwrap();
    assert_eq!(
        ch.next_iteration(second),
        Err(ConsultationStop::IterationLimit)
    );
    let Relation::Consults {
        max_iterations,
        timeout_secs,
        ..
    } = &mut f.relations[5]
    else {
        panic!()
    };
    *max_iterations = 0;
    *timeout_secs = 0;
    diagnostic(&f, "invalid_consult_limit", "relations[5].max_iterations");
    diagnostic(&f, "invalid_timeout_secs", "relations[5].timeout_secs");
}

#[test]
fn reports_require_ownership_and_cannot_make_an_unreachable_agent_ready() {
    let mut f = example();
    f.relations.remove(4);
    assert_eq!(
        f.compile_relationships().unwrap().reports["coder"]
            .result
            .port,
        "result"
    );
    f.relations.push(Relation::Reports {
        from: "coder".into(),
        to: "tester".into(),
        output: "result".into(),
    });
    diagnostic(&f, "invalid_report_owner", "relations[5].to");
    f.relations.remove(0);
    f.nodes[1].inputs.clear();
    diagnostic(&f, "unreachable_required_node", "nodes[1]");
    diagnostic(&f, "unreachable_required_node", "nodes[3]");
}

#[test]
fn invalid_ports_alternatives_cycles_and_old_semantics_fail_closed() {
    let mut f = example();
    f.nodes[1].inputs[0].format = "json:other".into();
    diagnostic(&f, "incompatible_format", "relations[0].input");
    let mut f = example();
    f.nodes[3].join = Some(Join::Selected {
        input: "other".into(),
    });
    diagnostic(&f, "invalid_join", "nodes[3].join");
    let mut f = example();
    let Relation::Feeds(c) = &mut f.relations[1] else {
        panic!()
    };
    c.from = "review".into();
    diagnostic(&f, "dependency_cycle", "nodes[3]");
    let mut f = example();
    let Relation::Feeds(c) = &mut f.relations[1] else {
        panic!()
    };
    c.to = "handover".into();
    diagnostic(&f, "unknown_agent", "relations[1].to");
    let unknown = include_str!("../../../tests/fixtures/flows/relationships-v3.toml")
        .replace("kind = \"consults\"", "kind = \"reschedules\"");
    assert!(parse_toml(&unknown).unwrap_err().contains("reschedules"));
    let ambiguous = include_str!("../../../tests/fixtures/flows/relationships-v3.toml")
        .replace(r#"kind = "all""#, r#"kind = "all", input = "patch""#);
    assert!(parse_toml(&ambiguous).is_err());
    let mut f = example();
    assert!(
        f.require_supported_version(VERSION_V2)
            .unwrap_err()
            .contains("unsupported flow version 3")
    );
    f.version = VERSION_V2;
    diagnostic(&f, "requires_v3", "relations");
    let mut f = example();
    f.version = 4;
    diagnostic(&f, "unsupported_version", "version");
}

#[test]
fn config_checks_the_delegating_role_and_validates_structured_outputs() {
    let f = example();
    let mut config = Config::default();
    assert!(validate_flow_with_config(&f, &config).is_empty());
    config.roles.get_mut("brain").unwrap().can_spawn = false;
    assert!(compile_relationship_plan(&f, &config).is_err());
    let ds = validate_flow_with_config(&f, &config);
    assert!(
        ds.iter()
            .any(|d| d.path == "relations[0].from" && d.code == "delegation_forbidden")
    );
}

#[test]
fn exchange_preserves_every_flow_fixture_and_builtin_template() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flows");
    let fixtures = std::fs::read_dir(dir)
        .unwrap()
        .map(|p| load(&p.unwrap().path()).unwrap());
    for original in fixtures.chain(builtin_typed_templates().values().cloned()) {
        let json = original.to_json().unwrap();
        let from_json = parse_json(&json).unwrap();
        let from_toml = parse_toml(&preview_toml(&from_json).unwrap()).unwrap();
        assert_eq!(original, from_toml);
        assert_eq!(from_toml.to_json().unwrap(), json);
        if original.version == VERSION_V3 {
            assert_eq!(
                original.compile_relationships().unwrap(),
                from_toml.compile_relationships().unwrap()
            );
        } else {
            let value: toml::Value = toml::from_str(&preview_toml(&original).unwrap()).unwrap();
            assert!(value.get("relations").is_none() && value.get("notes").is_none());
            assert!(
                value["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|n| n.get("join").is_none() && n.get("outputs").is_none())
            );
        }
    }
}
