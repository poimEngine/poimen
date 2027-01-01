use poimen_domain::flow::{Edge, Flow, Input, MAX_DOCUMENT_BYTES, Position};

const REVIEW: &[u8] = include_bytes!("../../../tests/fixtures/flows/review.json");
fn review() -> Flow {
    Flow::from_json(REVIEW).unwrap()
}

#[test]
fn round_trip_preserves_ids_positions_ports_and_branching() {
    let a = review();
    assert_eq!(a.nodes[1].position, Some(Position { x: 2, y: 0 }));
    assert_eq!(a.nodes[3].position, None);
    assert_eq!(a.nodes[3].inputs.len(), 2);
    assert_eq!(a.edges.len(), 4);
    assert_eq!(Flow::from_json(&a.to_json().unwrap()).unwrap(), a);
}

#[test]
fn invalid_references_name_the_offending_id() {
    for (field, expected) in [("from", "unknown producer"), ("to", "unknown consumer")] {
        let mut json: serde_json::Value = serde_json::from_slice(REVIEW).unwrap();
        json["edges"][0][field] = "absent".into();
        let error = Flow::from_json(&serde_json::to_vec(&json).unwrap()).unwrap_err();
        assert!(
            error.contains(expected) && error.contains("absent"),
            "{error}"
        );
    }
    let mut a = review();
    a.nodes.push(a.nodes[1].clone());
    assert_eq!(a.to_json().unwrap_err(), "duplicate node patch");
    let mut a = review();
    a.coordinator = "missing".into();
    assert!(a.validate().unwrap_err().contains("missing"));
}

#[test]
fn every_input_needs_one_distinct_compatible_producer() {
    let mut a = review();
    let last = a.edges.pop().unwrap();
    assert!(a.validate().unwrap_err().contains("review.tests"));
    a.edges.push(last.clone());
    a.edges.push(last);
    assert!(a.validate().unwrap_err().contains("already connected"));
    a.edges.pop();
    a.nodes[2].output = "text".into();
    assert!(a.validate().unwrap_err().contains("incompatible"));
    a.nodes[3].inputs[1].format = "text".into();
    a.edges[3].from = "patch".into();
    assert!(a.validate().unwrap_err().contains("duplicate dependency"));
}

#[test]
fn cycles_unsupported_versions_oversized_and_executable_fields_are_refused() {
    let mut a = review();
    a.nodes[0].inputs.push(Input {
        name: "back".into(),
        format: "json".into(),
    });
    a.edges.push(Edge {
        from: "review".into(),
        to: "plan".into(),
        input: "back".into(),
    });
    assert!(a.validate().unwrap_err().contains("cycle"));
    a.version = 99;
    assert!(a.validate().unwrap_err().contains("version"));
    assert!(Flow::from_json(&vec![0; MAX_DOCUMENT_BYTES + 1]).is_err());
    let mut v: serde_json::Value = serde_json::from_slice(REVIEW).unwrap();
    v["nodes"][0]["command"] = "unexpected".into();
    assert!(
        Flow::from_json(&serde_json::to_vec(&v).unwrap())
            .unwrap_err()
            .contains("command")
    );
}

#[test]
fn disconnected_islands_and_excessive_node_counts_are_rejected() {
    use poimen_domain::flow::{MAX_NODES, Node};
    let mut a = review();
    a.nodes.push(Node::simple("island", "reviewer", "text"));
    assert!(a.validate().unwrap_err().contains("disconnected"));

    let mut huge = Flow {
        version: 1,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: None,
        coordinator: "n0".into(),
        description: None,
        summary: None,
        when_to_use: None,
        example: None,
        max_attempts: None,
        timeout_secs: None,
        topics: vec![],
        nodes: (0..=MAX_NODES)
            .map(|i| Node::simple(format!("n{i}"), "coder", "text"))
            .collect(),
        edges: vec![],
    };
    assert!(huge.validate().unwrap_err().contains("maximum"));
    huge.nodes.truncate(1);
    assert!(huge.validate().is_ok());
}

#[test]
fn bounded_attempts_timeouts_and_permission_ceilings_are_validated() {
    use poimen_domain::flow::{
        DEFAULT_MAX_ATTEMPTS, DEFAULT_NODE_TIMEOUT_SECS, MAX_NODE_ATTEMPTS, MAX_NODE_TIMEOUT_SECS,
    };
    let mut f = review();
    assert_eq!(f.effective_max_attempts(&f.nodes[0]), DEFAULT_MAX_ATTEMPTS);
    assert_eq!(
        f.effective_timeout_secs(&f.nodes[0]),
        DEFAULT_NODE_TIMEOUT_SECS
    );

    f.max_attempts = Some(2);
    f.timeout_secs = Some(120);
    f.nodes[1].max_attempts = Some(4);
    f.nodes[1].timeout_secs = Some(300);
    f.nodes[1].max_permission_ceiling = Some("edit".into());
    f.validate().unwrap();
    assert_eq!(f.effective_max_attempts(&f.nodes[0]), 2);
    assert_eq!(f.effective_max_attempts(&f.nodes[1]), 4);
    assert_eq!(f.effective_timeout_secs(&f.nodes[0]), 120);
    assert_eq!(f.effective_timeout_secs(&f.nodes[1]), 300);

    // Invalid bounds must be rejected.
    let mut bad = f.clone();
    bad.max_attempts = Some(0);
    assert!(bad.validate().unwrap_err().contains("max_attempts"));

    let mut bad = f.clone();
    bad.nodes[0].max_attempts = Some(MAX_NODE_ATTEMPTS + 1);
    assert!(bad.validate().unwrap_err().contains("max_attempts"));

    let mut bad = f.clone();
    bad.timeout_secs = Some(0);
    assert!(bad.validate().unwrap_err().contains("timeout_secs"));

    let mut bad = f.clone();
    bad.nodes[0].timeout_secs = Some(MAX_NODE_TIMEOUT_SECS + 1);
    assert!(bad.validate().unwrap_err().contains("timeout_secs"));

    let mut bad = f.clone();
    bad.nodes[0].max_permission_ceiling = Some("sudo".into());
    assert!(
        bad.validate()
            .unwrap_err()
            .contains("max_permission_ceiling")
    );
}

#[test]
fn flow_v2_fields_round_trip_and_v1_rejects_v2_only_fields() {
    use poimen_domain::flow::{
        DiagnosticSeverity, FlowKind, MAX_PERSONA_BYTES, MAX_REPLICAS, Node, TopicSpec, VERSION_V2,
    };

    // V1 documents remain accepted unchanged, while v2 fields on v1 are rejected with field paths.
    let mut v1 = review();
    v1.kind = Some(FlowKind::Blackboard);
    v1.nodes[0].persona = Some("Not allowed on v1".into());
    v1.nodes[1].replicas = Some(2);
    let v1_diags = v1.diagnostics();
    assert!(v1_diags.iter().any(|d| d.is_error() && d.path == "kind"));
    assert!(
        v1_diags
            .iter()
            .any(|d| d.is_error() && d.path == "nodes[0].persona")
    );
    assert!(
        v1_diags
            .iter()
            .any(|d| d.is_error() && d.path == "nodes[1].replicas")
    );

    // Build a full v2 orchestrator-worker flow with 16 KiB persona, replicas, consumer group, vendor/model, guide, topics.
    let mut orch = Node::simple("orchestrator", "brain", "json");
    orch.start = true;
    orch.persona = Some("a".repeat(MAX_PERSONA_BYTES));
    orch.publishes = vec!["work".into()];
    orch.consumes = vec!["results".into()];

    let mut worker = Node::simple("worker", "coder", "text");
    worker.replicas = Some(4);
    worker.consumer_group = Some("coders".into());
    worker.vendor = Some("codex".into());
    worker.model = Some("o4-mini".into());
    worker.consumes = vec!["work".into()];
    worker.publishes = vec!["results".into()];

    let flow = Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(FlowKind::OrchestratorWorker),
        coordinator: "orchestrator".into(),
        description: Some("Parallel worker pool".into()),
        summary: Some("Fan-out tasks to coders".into()),
        when_to_use: Some("When subtasks are independent".into()),
        example: Some("Migrate four crates in parallel".into()),
        max_attempts: Some(3),
        timeout_secs: Some(600),
        topics: vec![
            TopicSpec {
                name: "work".into(),
                partitions: 4,
                max_messages: Some(32),
                description: Some("Tasks".into()),
            },
            TopicSpec {
                name: "results".into(),
                partitions: 1,
                max_messages: Some(32),
                description: Some("Completed reports".into()),
            },
        ],
        nodes: vec![orch, worker],
        edges: vec![],
    };

    let diags = flow.diagnostics();
    assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    let encoded = flow.to_json().unwrap();
    let decoded = Flow::from_json(&encoded).unwrap();
    assert_eq!(decoded, flow);
    assert_eq!(decoded.nodes[1].effective_replicas(), 4);
    assert_eq!(decoded.nodes[1].effective_consumer_group(), "coders");
    assert_eq!(decoded.nodes[0].effective_consumer_group(), "orchestrator");

    // Multi-diagnostic collection reports ALL errors & warnings in one pass with exact field paths.
    let mut broken = flow.clone();
    broken.nodes[0].persona = Some("x".repeat(MAX_PERSONA_BYTES + 1));
    broken.nodes[1].replicas = Some(MAX_REPLICAS + 1);
    broken.nodes[1].model = Some("--inject-flag".into());
    broken.nodes[1].publishes.push("ghost".into());
    broken.topics[0].partitions = 0;
    broken.topics[1].max_messages = None; // cyclic topic without max_messages -> warning
    let all = broken.diagnostics();
    assert!(
        all.iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.path == "nodes[0].persona")
    );
    assert!(
        all.iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.path == "nodes[1].replicas")
    );
    assert!(
        all.iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.path == "nodes[1].model")
    );
    assert!(
        all.iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.path == "nodes[1].publishes[1]")
    );
    assert!(
        all.iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.path == "topics[0].partitions")
    );
    assert!(all.iter().any(|d| {
        d.severity == DiagnosticSeverity::Warning
            && d.path == "topics[1].max_messages"
            && d.code == "unbounded_topic_loop"
    }));
}

#[test]
fn flow_v2_topology_rules_validate_all_five_kinds() {
    use poimen_domain::flow::{FlowKind, Node, TopicSpec, VERSION_V2};

    // Under-partitioned replicas produce a warning on nodes[1].replicas.
    let mut ow = Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(FlowKind::OrchestratorWorker),
        coordinator: "orch".into(),
        description: None,
        summary: Some("s".into()),
        when_to_use: Some("w".into()),
        example: None,
        max_attempts: None,
        timeout_secs: None,
        topics: vec![TopicSpec {
            name: "work".into(),
            partitions: 1,
            max_messages: Some(10),
            description: None,
        }],
        nodes: vec![
            Node {
                start: true,
                publishes: vec!["work".into()],
                ..Node::simple("orch", "brain", "json")
            },
            Node {
                replicas: Some(3),
                consumes: vec!["work".into()],
                ..Node::simple("worker", "coder", "text")
            },
        ],
        edges: vec![],
    };
    let diags = ow.diagnostics();
    assert!(!diags.iter().any(|d| d.is_error()), "{diags:?}");
    assert!(diags.iter().any(|d| d.code == "under_partitioned_topic"));

    // Removing `start = true` fails orchestrator-worker topology rule.
    ow.nodes[0].start = false;
    assert!(
        ow.diagnostics()
            .iter()
            .any(|d| d.is_error() && d.code == "topology_requires_start")
    );

    // Hierarchical without 2-tier topic chain is rejected.
    let bad_hier = Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(FlowKind::Hierarchical),
        coordinator: "dir".into(),
        description: None,
        summary: Some("s".into()),
        when_to_use: Some("w".into()),
        example: None,
        max_attempts: None,
        timeout_secs: None,
        topics: vec![
            TopicSpec {
                name: "t1".into(),
                partitions: 1,
                max_messages: Some(10),
                description: None,
            },
            TopicSpec {
                name: "t2".into(),
                partitions: 1,
                max_messages: Some(10),
                description: None,
            },
        ],
        nodes: vec![
            Node {
                start: true,
                publishes: vec!["t1".into()],
                ..Node::simple("dir", "brain", "json")
            },
            Node {
                consumes: vec!["t1".into()],
                ..Node::simple("w1", "coder", "text")
            },
            Node {
                consumes: vec!["t1".into()],
                ..Node::simple("w2", "tester", "text")
            },
        ],
        edges: vec![],
    };
    assert!(
        bad_hier
            .diagnostics()
            .iter()
            .any(|d| d.is_error() && d.code == "hierarchical_missing_depth")
    );

    // Blackboard with only 1 publisher is rejected.
    let bad_bb = Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(FlowKind::Blackboard),
        coordinator: "lead".into(),
        description: None,
        summary: Some("s".into()),
        when_to_use: Some("w".into()),
        example: None,
        max_attempts: None,
        timeout_secs: None,
        topics: vec![TopicSpec {
            name: "board".into(),
            partitions: 1,
            max_messages: Some(10),
            description: None,
        }],
        nodes: vec![
            Node {
                start: true,
                publishes: vec!["board".into()],
                ..Node::simple("lead", "architect", "json")
            },
            Node {
                consumes: vec!["board".into()],
                ..Node::simple("reader", "researcher", "text")
            },
        ],
        edges: vec![],
    };
    assert!(
        bad_bb
            .diagnostics()
            .iter()
            .any(|d| d.is_error() && d.code == "blackboard_requires_shared_topic")
    );

    // Market with < 3 instances is rejected.
    let bad_mkt = Flow {
        version: VERSION_V2,
        relations: Vec::new(),
        notes: Vec::new(),
        kind: Some(FlowKind::Market),
        coordinator: "maker".into(),
        description: None,
        summary: Some("s".into()),
        when_to_use: Some("w".into()),
        example: None,
        max_attempts: None,
        timeout_secs: None,
        topics: vec![
            TopicSpec {
                name: "rfp".into(),
                partitions: 1,
                max_messages: Some(5),
                description: None,
            },
            TopicSpec {
                name: "bids".into(),
                partitions: 1,
                max_messages: Some(5),
                description: None,
            },
        ],
        nodes: vec![
            Node {
                start: true,
                publishes: vec!["rfp".into()],
                consumes: vec!["bids".into()],
                ..Node::simple("maker", "reviewer", "json")
            },
            Node {
                consumes: vec!["rfp".into()],
                publishes: vec!["bids".into()],
                ..Node::simple("only-bidder", "architect", "text")
            },
        ],
        edges: vec![],
    };
    assert!(
        bad_mkt
            .diagnostics()
            .iter()
            .any(|d| d.is_error() && d.code == "market_requires_bidders")
    );
}
