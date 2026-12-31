use poimen_config::Config;
use poimen_daemon::{
    ResourceCommand, Store,
    controllers::patterns::{CompiledPattern, Decision, claim_ready},
    state_db_path,
};
use poimen_domain::{
    flow::Flow,
    lifecycle::{Action, Command, Evidence, Phase},
    topology::{MachineId, WorkspaceId},
};
use std::fs;
use uuid::Uuid;

fn example() -> Flow {
    Flow::from_json(include_bytes!("../../../tests/fixtures/flows/review.json")).unwrap()
}

fn compile(flow: Flow) -> CompiledPattern {
    CompiledPattern::compile(flow, &Config::default(), "base-7", "review change").unwrap()
}

#[test]
fn fixture_exchange_preserves_legacy_executable_revisions() {
    use poimen_config::patterns::{load, parse_json, parse_toml, preview_toml};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flows");
    for (file, digest) in [
        (
            "review.json",
            "f169fdc49df895205ea0ea4da5488c2fcc64b10b165179a89695e7625b7bd399",
        ),
        (
            "review.toml",
            "f169fdc49df895205ea0ea4da5488c2fcc64b10b165179a89695e7625b7bd399",
        ),
        (
            "blackboard.toml",
            "f2447080bf21e77dba3611612950efa2f6d527b13e17ea67aa448bcf15cc2b6e",
        ),
        (
            "bounded-timeout.toml",
            "bb938ae0b6058971f9c43ee2609038bca03eafa29f30220345ff7b3435415fb4",
        ),
        (
            "hierarchy.toml",
            "8cdb21bd3a118b35c09913e5798bae00ff3d0a4fa51cba1392f179fd63a78cae",
        ),
        (
            "proposal-selection.toml",
            "e52f164949b134230649cf83223b3ada179cd47d96b085d8791a3407951c7739",
        ),
    ] {
        let flow = load(&dir.join(file)).unwrap();
        let exchanged =
            parse_toml(&preview_toml(&parse_json(&flow.to_json().unwrap()).unwrap()).unwrap())
                .unwrap();
        assert_eq!(flow, exchanged);
        let compiled = compile(exchanged);
        assert_eq!(compiled.revision(), format!("sha256:{digest}"), "{file}");
        let plan = compiled.plan();
        let names: std::collections::BTreeMap<_, _> = plan
            .nodes
            .iter()
            .map(|n| (n.uid, n.name.as_str()))
            .collect();
        let actual: std::collections::BTreeSet<_> = plan
            .dependencies
            .iter()
            .map(|d| (names[&d.requires], names[&d.node_uid]))
            .collect();
        let expected = flow
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(actual, expected, "{file}");
    }
    let v3 = load(&dir.join("relationships-v3.toml")).unwrap();
    assert!(
        CompiledPattern::compile(v3, &Config::default(), "abc", "task")
            .unwrap_err()
            .contains("unsupported flow version 3")
    );
}

#[test]
fn revision_ignores_layout_and_order_but_tracks_changes_to_roles_and_wiring() {
    let a = compile(example());
    let mut reordered = example();
    reordered.nodes[1].position = None;
    reordered.nodes[3].inputs.reverse();
    reordered.nodes.reverse();
    reordered.edges.reverse();
    let b = compile(reordered);
    assert_eq!(a.revision(), b.revision());
    assert_ne!(a.plan().run_uid, b.plan().run_uid);
    let mut updated = example();
    updated.nodes[3].role = "auditor".into();
    assert_ne!(a.revision(), compile(updated).revision());
    let mut rewired = example();
    rewired.edges[3].input = "checks".into();
    rewired.nodes[3].inputs[1].name = "checks".into();
    assert_ne!(a.revision(), compile(rewired).revision());
    let mut invalid = example();
    invalid.nodes[2].role = "nonexistent".into();
    assert!(
        CompiledPattern::compile(invalid, &Config::default(), "abc", "task")
            .unwrap_err()
            .contains("nonexistent")
    );
}

#[test]
fn reopen_preserves_pending_attempts_and_blocks_review_until_both_results() {
    let dir = std::env::temp_dir().join(format!("pf-{}", Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    let mut db = Store::open(&dir).unwrap();
    let machine = MachineId::local();
    let workspace = WorkspaceId::new(1);
    let compiled = compile(example());
    let plan = compiled.plan().clone();
    let run = plan.run_uid;
    let register = ResourceCommand::RegisterPattern {
        workspace: workspace.to_string(),
        compiled: Box::new(compiled.clone()),
    };
    let request = Uuid::now_v7();
    let initial = db
        .commit_resource("operator", request, &machine, register.clone(), None)
        .unwrap();
    let pull = |db: &mut Store| {
        let v = db.resource(run).unwrap().resource_version;
        claim_ready(db, &machine, workspace, run, v).unwrap()
    };
    let advance = |db: &mut Store, action: Action| {
        let cmd = ResourceCommand::Execution {
            workspace: workspace.to_string(),
            command: Command::Advance {
                run_uid: run,
                expected_version: db.resource(run).unwrap().resource_version,
                action,
            },
        };
        db.commit_resource("controller", Uuid::now_v7(), &machine, cmd, None)
            .unwrap()
    };
    let evidence = |node_uid, attempt_uid| {
        let node = plan.nodes.iter().find(|n| n.uid == node_uid).unwrap();
        Action::Accept(Evidence {
            uid: Uuid::now_v7(),
            task_uid: plan.task_uid,
            node_uid,
            attempt_uid,
            input_revision: plan.input_revision.clone(),
            format: node.format.clone(),
            artifact_ref: format!("local/{}", node.name),
        })
    };
    assert!(matches!(
        pull(&mut db),
        Decision::Paused {
            phase: Phase::Queued,
            ..
        }
    ));
    let v = advance(&mut db, Action::Begin).resource_version;
    assert_eq!(
        claim_ready(&mut db, &machine, WorkspaceId::new(2), run, v)
            .unwrap_err()
            .code(),
        "forbidden"
    );
    let Decision::Start {
        node_uid: brain,
        attempt_uid: first,
        inputs,
        ..
    } = pull(&mut db)
    else {
        panic!()
    };
    assert!(inputs.is_empty());
    assert_eq!(
        claim_ready(&mut db, &machine, workspace, run, v)
            .unwrap_err()
            .code(),
        "conflict"
    );
    advance(&mut db, evidence(brain, first));
    let Decision::Start {
        node_uid: checks,
        attempt_uid: testing,
        inputs,
        role,
        ..
    } = pull(&mut db)
    else {
        panic!()
    };
    assert_eq!(role, "tester");
    assert_eq!(inputs["spec"].attempt_uid, first);
    // Interrupt between the two independent reservations.
    drop(db);
    let mut db = Store::open(&dir).unwrap();
    assert_eq!(
        db.commit_resource("operator", request, &machine, register, None)
            .unwrap(),
        initial
    );
    assert_eq!(
        db.resource(run).unwrap().spec["pattern"]["revision"],
        compiled.revision()
    );
    let Decision::Start {
        node_uid: patch,
        attempt_uid: coding,
        role,
        ..
    } = pull(&mut db)
    else {
        panic!()
    };
    assert_eq!(role, "coder");
    assert!(
        matches!(pull(&mut db),Decision::Reconcile(ids) if ids.len()==2 && ids.contains(&testing)&&ids.contains(&coding))
    );
    advance(&mut db, evidence(patch, coding));
    assert!(matches!(pull(&mut db),Decision::Reconcile(ids) if ids==[testing]));
    advance(&mut db, evidence(checks, testing));
    let Decision::Start {
        node_uid: review,
        attempt_uid: last,
        inputs,
        role,
        ..
    } = pull(&mut db)
    else {
        panic!()
    };
    assert_eq!(role, "reviewer");
    assert_eq!(inputs["tests"].attempt_uid, testing);
    assert_eq!(inputs["code"].attempt_uid, coding);
    assert_eq!(inputs.len(), 2);
    advance(&mut db, evidence(review, last));
    assert!(matches!(pull(&mut db), Decision::ReadyToFinish));
    advance(&mut db, Action::Finish);
    assert!(matches!(
        pull(&mut db),
        Decision::Paused {
            phase: Phase::Done,
            ..
        }
    ));
    drop(db);
    fs::remove_dir_all(state_db_path(&dir).parent().unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn consult_limit_survives_reopen_replay_and_new_attempts() {
    let dir = std::env::temp_dir().join(format!("pc-{}", Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    let mut store = Store::open(&dir).unwrap();
    let owner = MachineId::local();
    let w = WorkspaceId::new(1);
    let compiled = compile(example());
    let run = compiled.plan().run_uid;
    let cmd = ResourceCommand::RegisterPattern {
        workspace: w.to_string(),
        compiled: Box::new(compiled),
    };
    let send = |db: &mut Store, id, cmd| db.commit_resource("test", id, &owner, cmd, None);
    let advance = |db: &Store, action| ResourceCommand::Execution {
        workspace: w.to_string(),
        command: Command::Advance {
            run_uid: run,
            expected_version: db.resource(run).unwrap().resource_version,
            action,
        },
    };
    let step = |db: &mut Store, action| {
        let cmd = advance(db, action);
        send(db, Uuid::now_v7(), cmd)
    };
    send(&mut store, Uuid::now_v7(), cmd).unwrap();
    let begun = step(&mut store, Action::Begin).unwrap();
    let Decision::Start { attempt_uid, .. } =
        claim_ready(&mut store, &owner, w, run, begun.resource_version).unwrap()
    else {
        panic!()
    };
    let consult = |attempt_uid| Action::Consult {
        uid: Uuid::now_v7(),
        attempt_uid,
        evidence_ref: "result-7".into(),
    };
    let first = advance(&store, consult(attempt_uid));
    let req = Uuid::now_v7();
    let receipt = send(&mut store, req, first.clone()).unwrap();
    drop(store);
    let mut store = Store::open(&dir).unwrap();
    assert_eq!(send(&mut store, req, first).unwrap(), receipt);
    step(&mut store, consult(attempt_uid)).unwrap();
    let failed = step(&mut store, Action::AttemptFailed { attempt_uid }).unwrap();
    let Decision::Start {
        attempt_uid: next, ..
    } = claim_ready(&mut store, &owner, w, run, failed.resource_version).unwrap()
    else {
        panic!()
    };
    assert_eq!(
        step(&mut store, consult(attempt_uid)).unwrap_err().code(),
        "stale_attempt"
    );
    let third = consult(next);
    let Action::Consult { uid, .. } = third else {
        unreachable!()
    };
    let saved = step(&mut store, third).unwrap();
    let data = &store.resource(uid).unwrap().spec["body"];
    assert_eq!(data["round"], 3);
    assert_eq!(data["evidence_ref"], "result-7");
    assert!(
        matches!(claim_ready(&mut store,&owner,w,run,saved.resource_version).unwrap(),
        Decision::Paused {phase:Phase::Waiting,reason} if reason=="consultation_limit")
    );
    step(&mut store, Action::Resume).unwrap();
    assert_eq!(
        step(&mut store, consult(next)).unwrap_err().code(),
        "invalid_transition"
    );
    step(&mut store, Action::Cancel).unwrap();
    step(&mut store, Action::StopConfirmed { attempt_uid: next }).unwrap();
    step(&mut store, Action::Purge).unwrap();
    assert_eq!(store.resource(uid).unwrap_err().code(), "not_found");
    drop(store);
    fs::remove_dir_all(state_db_path(&dir).parent().unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_local_evidence_is_rejected_before_registration() {
    assert!(
        CompiledPattern::compile(example(), &Config::default(), "base", &"a".repeat(40_000))
            .is_err()
    );
    let mut unsupported = example();
    unsupported.nodes[3].output = "unsupported/v1".into();
    assert!(
        CompiledPattern::compile(unsupported, &Config::default(), "base", "test")
            .unwrap_err()
            .contains("unsupported")
    );
    assert!(
        CompiledPattern::compile(example(), &Config::default(), "bad revision", "test").is_err()
    );
    let extra = Flow::from_json(include_bytes!(
        "../../../tests/fixtures/flows/extra-permissions.json"
    ))
    .unwrap();
    let err = CompiledPattern::compile(extra, &Config::default(), "base", "test").unwrap_err();
    assert!(err.contains("max_permission_ceiling"), "{err}");
}

#[test]
fn all_built_in_typed_templates_compile_and_reach_verified_completion() {
    let cfg = Config::default();
    let templates = poimen_config::builtin_typed_templates();
    assert!(
        templates.len() >= 18,
        "expected 10 A20 + 8 Shepherd typed templates, got {}",
        templates.len()
    );
    let dir = std::env::temp_dir().join(format!("pt-all-{}", Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    let mut store = Store::open(&dir).unwrap();
    let machine = MachineId::local();
    let workspace = WorkspaceId::new(1);

    for (name, flow) in templates {
        let compiled = CompiledPattern::compile(flow.clone(), &cfg, "rev-1", name)
            .unwrap_or_else(|e| panic!("template {name} failed to compile: {e}"));
        let plan = compiled.plan().clone();
        let run = plan.run_uid;
        store
            .commit_resource(
                "operator",
                Uuid::now_v7(),
                &machine,
                ResourceCommand::RegisterPattern {
                    workspace: workspace.to_string(),
                    compiled: Box::new(compiled),
                },
                None,
            )
            .unwrap();
        let advance = |store: &mut Store, action: Action| {
            let v = store.resource(run).unwrap().resource_version;
            store
                .commit_resource(
                    "controller",
                    Uuid::now_v7(),
                    &machine,
                    ResourceCommand::Execution {
                        workspace: workspace.to_string(),
                        command: Command::Advance {
                            run_uid: run,
                            expected_version: v,
                            action,
                        },
                    },
                    None,
                )
                .unwrap()
        };
        advance(&mut store, Action::Begin);
        let mut completed_nodes = 0usize;
        loop {
            let v = store.resource(run).unwrap().resource_version;
            match claim_ready(&mut store, &machine, workspace, run, v).unwrap() {
                Decision::Start {
                    node_uid,
                    attempt_uid,
                    ..
                } => {
                    let node = plan.nodes.iter().find(|n| n.uid == node_uid).unwrap();
                    advance(
                        &mut store,
                        Action::Accept(Evidence {
                            uid: Uuid::now_v7(),
                            task_uid: plan.task_uid,
                            node_uid,
                            attempt_uid,
                            input_revision: plan.input_revision.clone(),
                            format: node.format.clone(),
                            artifact_ref: format!("local/{name}/{}", node.name),
                        }),
                    );
                    completed_nodes += 1;
                }
                Decision::ReadyToFinish => {
                    advance(&mut store, Action::Finish);
                    break;
                }
                other => panic!("unexpected decision for template {name}: {other:?}"),
            }
        }
        assert_eq!(completed_nodes, flow.nodes.len(), "template {name}");
        assert_eq!(store.resource(run).unwrap().status.phase, "done");
    }

    drop(store);
    fs::remove_dir_all(state_db_path(&dir).parent().unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn attempt_budget_bounds_retries_and_returns_exhausted() {
    let mut flow = example();
    flow.max_attempts = Some(2);
    let compiled = compile(flow);
    let plan = compiled.plan().clone();
    let run = plan.run_uid;
    let dir = std::env::temp_dir().join(format!("pt-bound-{}", Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    let mut store = Store::open(&dir).unwrap();
    let machine = MachineId::local();
    let workspace = WorkspaceId::new(1);
    store
        .commit_resource(
            "operator",
            Uuid::now_v7(),
            &machine,
            ResourceCommand::RegisterPattern {
                workspace: workspace.to_string(),
                compiled: Box::new(compiled),
            },
            None,
        )
        .unwrap();
    let advance = |store: &mut Store, action: Action| {
        let v = store.resource(run).unwrap().resource_version;
        store
            .commit_resource(
                "controller",
                Uuid::now_v7(),
                &machine,
                ResourceCommand::Execution {
                    workspace: workspace.to_string(),
                    command: Command::Advance {
                        run_uid: run,
                        expected_version: v,
                        action,
                    },
                },
                None,
            )
            .unwrap()
    };
    advance(&mut store, Action::Begin);

    // Attempt 1 fails.
    let v = store.resource(run).unwrap().resource_version;
    let Decision::Start {
        attempt_uid: a1, ..
    } = claim_ready(&mut store, &machine, workspace, run, v).unwrap()
    else {
        panic!("expected first attempt");
    };
    advance(&mut store, Action::AttemptFailed { attempt_uid: a1 });

    // Attempt 2 fails.
    let v = store.resource(run).unwrap().resource_version;
    let Decision::Start {
        attempt_uid: a2, ..
    } = claim_ready(&mut store, &machine, workspace, run, v).unwrap()
    else {
        panic!("expected second attempt");
    };
    advance(&mut store, Action::AttemptFailed { attempt_uid: a2 });

    // Third attempt must be blocked: claim_ready reports Exhausted.
    let v = store.resource(run).unwrap().resource_version;
    assert!(matches!(
        claim_ready(&mut store, &machine, workspace, run, v).unwrap(),
        Decision::Exhausted {
            ref node,
            attempts: 2,
            max_attempts: 2,
        } if node == "plan"
    ));
    advance(&mut store, Action::Fail);
    assert_eq!(store.resource(run).unwrap().status.phase, "error");

    drop(store);
    fs::remove_dir_all(state_db_path(&dir).parent().unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
}
