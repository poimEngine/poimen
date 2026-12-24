use poimen_daemon::{Receipt, ResourceCommand, ResourceError, Store, state_db_path};
use poimen_domain::{
    lifecycle::{Action, Command, Dependency, Evidence, Node, Plan, WaitFor},
    resource::{Mutation, Spec},
    topology::MachineId,
};
use rusqlite::Connection;
use std::{fs, path::PathBuf};
use uuid::Uuid;

struct Fixture {
    db: Store,
    path: TestDir,
    plan: Plan,
    version: u64,
}

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(state_db_path(&self.0).parent().unwrap());
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(command: Command) -> ResourceCommand {
    ResourceCommand::Execution {
        workspace: "w1".into(),
        command,
    }
}

fn send(db: &mut Store, id: Uuid, cmd: ResourceCommand) -> Result<Receipt, ResourceError> {
    db.commit_resource("controller", id, &MachineId::local(), cmd, None)
}

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("life-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        let db = Store::open(&path).unwrap();
        let nodes: Vec<_> = ["before", "after", "report"]
            .into_iter()
            .map(|name| Node {
                uid: Uuid::now_v7(),
                name: name.into(),
                format: "table/v1".into(),
            })
            .collect();
        let dependencies = (0..2)
            .map(|i| Dependency {
                uid: Uuid::now_v7(),
                node_uid: nodes[2].uid,
                requires: nodes[i].uid,
            })
            .collect();
        let plan = Plan {
            run_uid: Uuid::now_v7(),
            task_uid: Uuid::now_v7(),
            goal: "compare".into(),
            input_revision: "v9".into(),
            nodes,
            dependencies,
        };
        Self {
            path: TestDir(path),
            db,
            plan,
            version: 0,
        }
    }

    fn create(&mut self) {
        let receipt = send(
            &mut self.db,
            Uuid::now_v7(),
            command(Command::Create(self.plan.clone())),
        )
        .unwrap();
        assert_eq!(receipt.uid, self.plan.run_uid);
        assert_eq!((receipt.resource_version, receipt.seq), (1, 7));
        self.version = 1;
    }

    fn advance(&self, action: Action) -> ResourceCommand {
        command(Command::Advance {
            run_uid: self.plan.run_uid,
            expected_version: self.version,
            action,
        })
    }

    fn apply(&mut self, action: Action) -> Receipt {
        let cmd = self.advance(action);
        let receipt = send(&mut self.db, Uuid::now_v7(), cmd).unwrap();
        assert_eq!(receipt.generation, 1);
        assert!(receipt.resource_version > self.version);
        self.version = receipt.resource_version;
        receipt
    }

    fn reject(&mut self, action: Action, code: &str) {
        let before = self.counts();
        let cmd = self.advance(action);
        assert_eq!(
            send(&mut self.db, Uuid::now_v7(), cmd).unwrap_err().code(),
            code
        );
        assert_eq!(before, self.counts());
    }

    fn counts(&self) -> [i64; 5] {
        let conn = Connection::open(state_db_path(&self.path.0)).unwrap();
        [
            "resources",
            "effects",
            "changes",
            "event_log",
            "retired_resources",
        ]
        .map(|name| {
            conn.query_row(&format!("SELECT count(*) FROM {name}"), [], |r| r.get(0))
                .unwrap()
        })
    }

    fn start(&mut self, n: usize) -> Uuid {
        let attempt_uid = Uuid::now_v7();
        self.apply(Action::Start {
            node_uid: self.plan.nodes[n].uid,
            attempt_uid,
        });
        attempt_uid
    }

    fn output(&self, n: usize, attempt_uid: Uuid) -> Evidence {
        Evidence {
            uid: Uuid::now_v7(),
            task_uid: self.plan.task_uid,
            node_uid: self.plan.nodes[n].uid,
            attempt_uid,
            format: "table/v1".into(),
            artifact_ref: "local/report".into(),
            input_revision: "v9".into(),
        }
    }

    fn phase(&self, id: Uuid) -> String {
        self.db.resource(id).unwrap().status.phase
    }
}

#[test]
fn retry_after_reopen_and_rebuild_returns_original_receipt_and_fences_old_producer() {
    let mut f = Fixture::new();
    f.create();
    f.apply(Action::Begin);
    let attempt_uid = Uuid::now_v7();
    let node_uid = f.plan.nodes[0].uid;
    let cmd = f.advance(Action::Start {
        node_uid,
        attempt_uid,
    });
    let id = Uuid::now_v7();
    let first = send(&mut f.db, id, cmd.clone()).unwrap();
    f.version = first.resource_version;
    let counts = f.counts();
    drop(f.db);
    f.db = Store::open(&f.path.0).unwrap();
    assert_eq!(send(&mut f.db, id, cmd.clone()).unwrap(), first);
    assert_eq!(counts, f.counts());
    assert_eq!(
        send(&mut f.db, Uuid::now_v7(), cmd.clone())
            .unwrap_err()
            .code(),
        "conflict"
    );
    let changed = f.advance(Action::Cancel);
    assert_eq!(
        send(&mut f.db, id, changed).unwrap_err().code(),
        "idempotency_conflict"
    );
    f.reject(
        Action::Start {
            node_uid,
            attempt_uid: Uuid::now_v7(),
        },
        "invalid_transition",
    );
    f.apply(Action::AttemptFailed { attempt_uid });
    f.reject(
        Action::Start {
            node_uid,
            attempt_uid,
        },
        "conflict",
    );
    let next = f.start(0);
    f.db.rebuild_projection().unwrap();
    f.reject(Action::Accept(f.output(0, attempt_uid)), "stale_attempt");
    assert_eq!(f.phase(node_uid), "working");
    assert_eq!(f.phase(attempt_uid), "error");
    let mut restored = Fixture::new();
    restored.db.restore_journal(&f.db).unwrap();
    assert_eq!(send(&mut restored.db, id, cmd).unwrap(), first);
    assert_eq!(restored.phase(next), "working");
    f.apply(Action::Accept(f.output(0, next)));
    assert_eq!(f.phase(node_uid), "done");
}

#[test]
fn two_outputs_unblock_only_their_consumer_and_retention_guards_deletion() {
    let mut f = Fixture::new();
    f.create();
    let run = f.plan.run_uid;
    let report = f.plan.nodes[2].uid;
    f.reject(Action::Finish, "invalid_transition");
    f.apply(Action::Begin);
    f.reject(Action::Finish, "missing_evidence");
    let a = f.start(0);
    let b = f.start(1);
    f.apply(Action::Wait(WaitFor::Evidence));
    let first = f.output(0, a);
    let second = f.output(1, b);
    f.apply(Action::Accept(first.clone()));
    assert_eq!(f.phase(report), "waiting");
    assert_eq!(f.phase(f.plan.dependencies[0].uid), "satisfied");
    f.apply(Action::Resume);
    f.reject(
        Action::Start {
            node_uid: report,
            attempt_uid: Uuid::now_v7(),
        },
        "invalid_transition",
    );
    f.apply(Action::Accept(second.clone()));
    assert_eq!(f.phase(report), "ready");
    let c = f.start(2);
    let last = f.output(2, c);
    f.apply(Action::Wait(WaitFor::Operator));
    f.apply(Action::Accept(last.clone()));
    assert_eq!(f.phase(run), "waiting");
    f.reject(Action::Finish, "invalid_transition");
    f.apply(Action::Resume);
    f.apply(Action::Finish);
    assert_eq!(f.phase(f.plan.task_uid), "done");
    assert_eq!(f.phase(run), "done");
    f.reject(Action::Cancel, "invalid_transition");
    for ev in [first, second, last] {
        assert!(
            f.db.resource(ev.uid)
                .unwrap()
                .finalizers
                .contains("poimen/artifact")
        );
        f.reject(Action::Purge, "cleanup_required");
        f.apply(Action::ReleaseArtifact { result_uid: ev.uid });
    }
    let final_receipt = f.apply(Action::Purge);
    assert!(matches!(f.db.resource(run), Err(ResourceError::Missing)));
    assert_eq!(f.counts()[4], 13);
    f.db.rebuild_projection().unwrap();
    assert_eq!(f.counts()[0], 0);
    assert_eq!(f.counts()[2], final_receipt.seq as i64);
    assert_eq!(
        send(
            &mut f.db,
            Uuid::now_v7(),
            command(Command::Create(f.plan.clone()))
        )
        .unwrap_err()
        .code(),
        "conflict"
    );
}

#[test]
fn cancel_does_not_release_process_or_execution_until_last_stop() {
    let mut f = Fixture::new();
    f.create();
    f.apply(Action::Begin);
    let a = f.start(0);
    let b = f.start(1);
    f.apply(Action::Cancel);
    let run = f.plan.run_uid;
    assert_eq!(f.phase(run), "cancel_pending");
    assert!(
        f.db.resource(a)
            .unwrap()
            .finalizers
            .contains("poimen/process")
    );
    f.reject(Action::Accept(f.output(0, a)), "invalid_transition");
    f.reject(Action::Purge, "cleanup_required");
    f.reject(
        Action::StopConfirmed {
            attempt_uid: Uuid::now_v7(),
        },
        "stale_attempt",
    );
    f.apply(Action::StopConfirmed { attempt_uid: b });
    f.db.rebuild_projection().unwrap();
    assert_eq!(f.phase(run), "cancel_pending");
    assert!(
        f.db.resource(run)
            .unwrap()
            .finalizers
            .contains("poimen/execution")
    );
    f.apply(Action::StopConfirmed { attempt_uid: a });
    for uid in [a, b, run, f.plan.task_uid, f.plan.nodes[2].uid] {
        assert_eq!(f.phase(uid), "cancelled");
        assert!(f.db.resource(uid).unwrap().finalizers.is_empty());
    }
    f.reject(Action::Resume, "invalid_transition");
    f.apply(Action::Purge);
    assert_eq!(f.counts()[0], 0);
}

#[test]
fn wrong_authority_or_evidence_and_untyped_writes_are_rejected() {
    let mut f = Fixture::new();
    f.create();
    let start = f.advance(Action::Begin);
    assert_eq!(
        f.db.commit_resource(
            "controller",
            Uuid::now_v7(),
            &MachineId::parse("other").unwrap(),
            start,
            None
        )
        .unwrap_err()
        .code(),
        "forbidden"
    );
    let other = ResourceCommand::Execution {
        workspace: "w2".into(),
        command: Command::Advance {
            run_uid: f.plan.run_uid,
            expected_version: 1,
            action: Action::Begin,
        },
    };
    assert_eq!(
        send(&mut f.db, Uuid::now_v7(), other).unwrap_err().code(),
        "forbidden"
    );
    f.apply(Action::Begin);
    let a = f.start(0);
    let output = f.output(0, a);
    for wrong in [
        Evidence {
            task_uid: Uuid::now_v7(),
            ..output.clone()
        },
        Evidence {
            node_uid: f.plan.nodes[1].uid,
            ..output.clone()
        },
        Evidence {
            input_revision: "old".into(),
            ..output.clone()
        },
        Evidence {
            format: "text".into(),
            ..output.clone()
        },
        Evidence {
            artifact_ref: " ".into(),
            ..output.clone()
        },
    ] {
        f.reject(Action::Accept(wrong), "invalid_evidence");
    }
    assert_eq!(
        f.db.change_resource(
            a,
            &MachineId::local(),
            1,
            Mutation::RemoveFinalizer("poimen/process".into())
        )
        .unwrap_err()
        .code(),
        "invalid_transition"
    );
    let forged = f.db.resource(a).unwrap().spec;
    assert!(
        f.db.create_resource(
            "Attempt".into(),
            MachineId::local(),
            "w1".parse().unwrap(),
            "fake".into(),
            forged.clone()
        )
        .is_err()
    );
    let plain =
        f.db.create_resource(
            "Task".into(),
            MachineId::local(),
            "w1".parse().unwrap(),
            "other".into(),
            Spec::new(),
        )
        .unwrap();
    assert!(
        f.db.change_resource(
            plain.uid,
            &MachineId::local(),
            1,
            Mutation::ReplaceSpec(forged)
        )
        .is_err()
    );
    f.apply(Action::Accept(output));
}

#[test]
fn invalid_graph_or_mid_transaction_constraint_failure_leaves_no_projection() {
    let mut f = Fixture::new();
    let mut cycle = f.plan.clone();
    cycle.dependencies.push(Dependency {
        uid: Uuid::now_v7(),
        node_uid: cycle.nodes[0].uid,
        requires: cycle.nodes[2].uid,
    });
    let mut duplicate = f.plan.clone();
    duplicate.nodes[0].uid = duplicate.task_uid;
    let mut missing = f.plan.clone();
    missing.dependencies[0].requires = Uuid::now_v7();
    let mut oversized = f.plan.clone();
    oversized.goal = "x".repeat(poimen_protocol::MAX_FRAME_LEN);
    for invalid in [cycle, duplicate, missing, oversized] {
        assert!(send(&mut f.db, Uuid::now_v7(), command(Command::Create(invalid))).is_err());
        assert_eq!(f.counts(), [0; 5]);
    }
    let db = Connection::open(state_db_path(&f.path.0)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_last BEFORE INSERT ON resources WHEN NEW.kind='Run'
        BEGIN SELECT RAISE(ABORT,'simulate write failure'); END;",
    )
    .unwrap();
    assert!(
        send(
            &mut f.db,
            Uuid::now_v7(),
            command(Command::Create(f.plan.clone()))
        )
        .is_err()
    );
    assert_eq!(f.counts(), [0; 5]);
    db.execute_batch("DROP TRIGGER fail_last").unwrap();
    f.create();
    f.apply(Action::Begin);
    f.apply(Action::Fail);
    assert_eq!(f.phase(f.plan.run_uid), "error");
    f.reject(Action::Begin, "invalid_transition");
}

#[test]
fn watch_publishes_the_run_after_its_members_and_replay_is_silent() {
    use poimen_daemon::watch::{Change, Next, Scope, Source};
    let mut f = Fixture::new();
    let scope = Scope {
        origin: "local".into(),
        principal: "controller".into(),
        permission_epoch: 1,
        workspace: "w1".into(),
        kind: None,
        target: None,
        phase: None,
        threads: false,
    };
    let mut reader = f.db.watch_reader(scope.clone()).unwrap();
    let Next::Watch(mut cursor) = reader.list(&scope, None).unwrap().next else {
        panic!()
    };
    f.create();
    for index in 1..=7 {
        let frame = reader.watch(&scope, &cursor).unwrap().unwrap();
        let Change::Added { resource } = frame.change else {
            panic!()
        };
        assert_eq!(resource.uid == f.plan.run_uid, index == 7);
        cursor = frame.cursor;
    }
    let id = Uuid::now_v7();
    let begin = f.advance(Action::Begin);
    let receipt = send(&mut f.db, id, begin.clone()).unwrap();
    for uid in [f.plan.task_uid, f.plan.run_uid] {
        let frame = reader.watch(&scope, &cursor).unwrap().unwrap();
        let Change::Modified { resource } = frame.change else {
            panic!()
        };
        assert_eq!(resource.uid, uid);
        assert_eq!(resource.status.phase, "working");
        cursor = frame.cursor;
    }
    assert_eq!(send(&mut f.db, id, begin).unwrap(), receipt);
    assert!(reader.watch(&scope, &cursor).unwrap().is_none());
}

#[test]
fn operator_text_replays_privately_and_shares_the_consultation_budget() {
    let mut f = Fixture::new();
    f.create();
    f.apply(Action::Begin);
    let attempt_uid = f.start(0);
    let ask = |uid, text: &str| Action::Ask {
        attempt_uid,
        uid,
        text: text.into(),
    };
    let uid = Uuid::now_v7();
    for invalid in ["  ", "line\nbreak", &"x".repeat(8193)] {
        f.reject(ask(uid, invalid), "invalid_evidence");
    }
    f.apply(ask(uid, "Private prompt"));
    assert_eq!(f.phase(uid), "waiting");
    f.reject(ask(Uuid::now_v7(), "Second question"), "invalid_transition");
    f.apply(Action::Answer {
        question_uid: uid,
        text: "Private answer".into(),
    });
    f.reject(
        Action::Answer {
            question_uid: uid,
            text: "Replacement".into(),
        },
        "invalid_transition",
    );
    f.db.rebuild_projection().unwrap();
    assert_eq!(f.phase(uid), "satisfied");
    let db = Connection::open(state_db_path(&f.path.0)).unwrap();
    let pair: (String, String) = db
        .query_row("SELECT prompt,answer FROM pattern_questions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(pair, ("Private prompt".into(), "Private answer".into()));
    assert_eq!(db.query_row("SELECT COUNT(*) FROM event_log WHERE entity <> 'pattern_questions' AND body LIKE '%Private%'",[],|r|r.get::<_,u32>(0)).unwrap(),0);
    f.apply(Action::Consult {
        uid: Uuid::now_v7(),
        attempt_uid,
        evidence_ref: "v9".into(),
    });
    f.apply(ask(Uuid::now_v7(), "Last question"));
    assert_eq!(f.phase(f.plan.run_uid), "waiting");
    f.apply(Action::Cancel);
    f.apply(Action::StopConfirmed { attempt_uid });
    f.apply(Action::Purge);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM pattern_questions", [], |r| r
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
}
