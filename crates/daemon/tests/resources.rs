use poimen_daemon::{ResourceError, Store, state_db_path};
use poimen_domain::resource::{
    Condition, ConditionValue, Mutation, Rejection, Resource, Spec, Status, Transition,
};
use poimen_domain::topology::MachineId;
use rusqlite::{Connection, params};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use uuid::Uuid;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("res-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn task(&self) -> (Store, Resource) {
        let mut store = Store::open(&self.0).unwrap();
        let task = store
            .create_resource(
                "Task".into(),
                MachineId::local(),
                "w1".parse().unwrap(),
                "run tests".into(),
                Spec::new(),
            )
            .unwrap();
        assert_eq!(task.uid.get_version_num(), 7);
        (store, task)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn same_expected_version_has_exactly_one_winner_and_one_conflict() {
    let dir = Fixture::new();
    let (store, task) = dir.task();
    let writer = Arc::new(Mutex::new(store));
    let gate = Arc::new(Barrier::new(2));
    let handles = ["a", "b"].map(|target| {
        let writer = writer.clone();
        let gate = gate.clone();
        thread::spawn(move || {
            let change = Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!(target))]));
            gate.wait();
            writer
                .lock()
                .unwrap()
                .change_resource(task.uid, &MachineId::local(), 1, change)
        })
    });
    let results = handles.map(|h| h.join().unwrap());
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Ok((_, Transition::Modified))))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(ResourceError::Rejected(Rejection::Conflict))))
            .count(),
        1
    );
    drop(writer);
    let mut store = Store::open(&dir.0).unwrap();
    let read = store.resource(task.uid).unwrap();
    assert_eq!((read.resource_version, read.generation), (2, 2));
    let (same, op) = store
        .change_resource(
            task.uid,
            &MachineId::local(),
            2,
            Mutation::ReplaceSpec(read.spec.clone()),
        )
        .unwrap();
    assert_eq!(op, Transition::Unchanged);
    assert_eq!(same, read);
    let mut observation = Status {
        phase: "working".into(),
        observed_generation: 1,
        reason: "started".into(),
        updated_at: 20,
        conditions: vec![Condition {
            kind: "Ready".into(),
            value: ConditionValue::True,
            reason: "attached".into(),
            last_transition_at: 20,
        }],
    };
    assert!(matches!(
        store.change_resource(
            task.uid,
            &MachineId::local(),
            2,
            Mutation::Observe(observation.clone())
        ),
        Err(ResourceError::Rejected(Rejection::Invalid))
    ));
    observation.observed_generation = 2;
    let (updated, _) = store
        .change_resource(
            task.uid,
            &MachineId::local(),
            2,
            Mutation::Observe(observation.clone()),
        )
        .unwrap();
    assert_eq!((updated.resource_version, updated.generation), (3, 2));
    assert_eq!(store.resource(task.uid).unwrap().status, observation);
    assert_eq!(
        store
            .change_resource(
                task.uid,
                &MachineId::local(),
                3,
                Mutation::Observe(observation)
            )
            .unwrap()
            .1,
        Transition::Unchanged
    );
}

#[test]
fn ownership_and_pending_cleanup_are_enforced_by_both_layers() {
    let dir = Fixture::new();
    let (mut store, task) = dir.task();
    let owner = MachineId::local();
    let uid = task.uid;
    let other = MachineId::parse("another").unwrap();
    assert!(matches!(
        store.change_resource(uid, &other, 1, Mutation::RequestDeletion),
        Err(ResourceError::Rejected(Rejection::WrongOwner))
    ));
    let db = Connection::open(state_db_path(&dir.0)).unwrap();
    assert!(db.execute("UPDATE resources SET document=json_set(document,'$.owner_machine','other','$.resource_version',2)", []).is_err());
    assert!(matches!(
        store.change_resource(uid, &owner, 1, Mutation::Delete),
        Err(ResourceError::Rejected(Rejection::CleanupRequired))
    ));
    store
        .change_resource(uid, &owner, 1, Mutation::AddFinalizer("pty".into()))
        .unwrap();
    let (pending, _) = store
        .change_resource(uid, &owner, 2, Mutation::RequestDeletion)
        .unwrap();
    assert_eq!((pending.resource_version, pending.generation), (3, 1));
    assert!(db.execute("DELETE FROM resources", []).is_err());
    assert!(matches!(
        store.change_resource(uid, &owner, 3, Mutation::Delete),
        Err(ResourceError::Rejected(Rejection::CleanupRequired))
    ));
    assert!(matches!(
        store.change_resource(uid, &owner, 3, Mutation::AddFinalizer("new".into())),
        Err(ResourceError::Rejected(Rejection::Deleting))
    ));
    store
        .change_resource(uid, &owner, 3, Mutation::RemoveFinalizer("pty".into()))
        .unwrap();
    let (deleted, op) = store
        .change_resource(uid, &owner, 4, Mutation::Delete)
        .unwrap();
    assert_eq!((op, deleted.resource_version), (Transition::Deleted, 5));
    assert!(matches!(store.resource(uid), Err(ResourceError::Missing)));
    assert!(
        db.execute(
            "INSERT INTO resources(uid,document) VALUES(?1,?2)",
            params![uid.to_string(), serde_json::to_string(&task).unwrap()]
        )
        .is_err()
    );
    let version: u64 = db
        .query_row(
            "SELECT resource_version FROM retired_resources WHERE uid=?1",
            [uid.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, 5);
}

#[test]
fn invalid_uids_are_rejected() {
    let result = Resource::new(
        Uuid::nil(),
        "Task".into(),
        MachineId::local(),
        "w1".parse().unwrap(),
        "sample".into(),
        Spec::new(),
        0,
    );
    assert_eq!(result, Err(Rejection::Invalid));
}
