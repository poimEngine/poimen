use poimen_daemon::{ResourceCommand, ResourceError, Store, state_db_path};
use poimen_domain::{
    bus::MessageKind,
    resource::{Mutation, Spec},
    topology::MachineId,
};
use rusqlite::Connection;
use serde_json::json;
use std::{fs, path::PathBuf};
use uuid::Uuid;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("event-{}", Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn store(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
    fn db(&self) -> Connection {
        Connection::open(state_db_path(&self.0)).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}
fn create(uid: Uuid) -> ResourceCommand {
    ResourceCommand::Create {
        uid,
        kind: "Task".into(),
        workspace: "w1".into(),
        name: "test".into(),
        spec: Spec::from_iter([("target".into(), json!("B"))]),
    }
}

#[test]
fn retry_after_restart_returns_original_receipt_and_digest_conflicts_are_explicit() {
    let dir = Fixture::new();
    let mut store = dir.store();
    let actor = "worker";
    let origin = MachineId::local();
    let target = MachineId::parse("B").unwrap();
    let id = Uuid::now_v7();
    let uid = Uuid::now_v7();
    let expected = store
        .commit_resource(actor, id, &origin, create(uid), Some(&target))
        .unwrap();
    drop(store);
    let mut store = dir.store();
    let actual = store
        .commit_resource(actor, id, &origin, create(uid), Some(&target))
        .unwrap();
    assert_eq!(actual, expected);
    assert!(matches!(
        store.commit_resource(actor, id, &origin, create(uid), None),
        Err(ResourceError::IdempotencyConflict)
    ));
    assert!(matches!(
        store.commit_resource(actor, id, &origin, create(Uuid::now_v7()), Some(&target)),
        Err(ResourceError::IdempotencyConflict)
    ));
    let db = dir.db();
    for table in ["changes", "effects", "resources", "outbox"] {
        assert_eq!(count(&db, table), 1);
    }
    let no_change = store
        .commit_resource(
            actor,
            Uuid::now_v7(),
            &origin,
            ResourceCommand::Change {
                uid,
                expected_version: 1,
                change: Mutation::RemoveFinalizer("missing".into()),
            },
            Some(&target),
        )
        .unwrap();
    assert!(!no_change.changed);
    assert!(no_change.message_uid.is_none());
    assert_eq!(no_change.seq, 1);
    assert_eq!(count(&db, "changes"), 1);
    assert_eq!(count(&db, "outbox"), 1);
}

#[test]
fn only_the_journal_is_needed_to_restore_live_and_retired_resources_and_v1_data() {
    let from = Fixture::new();
    let into = Fixture::new();
    let mut store = from.store();
    let origin = MachineId::local();
    let uid = Uuid::now_v7();
    let id = Uuid::now_v7();
    let receipt = store
        .commit_resource("agent", id, &origin, create(uid), Some(&origin))
        .unwrap();
    store
        .change_resource(uid, &origin, 1, Mutation::AddFinalizer("pty".into()))
        .unwrap();
    let gone = store
        .create_resource(
            "Task".into(),
            origin.clone(),
            "w1".parse().unwrap(),
            "gone".into(),
            Spec::new(),
        )
        .unwrap();
    store
        .change_resource(gone.uid, &origin, 1, Mutation::RequestDeletion)
        .unwrap();
    store
        .change_resource(gone.uid, &origin, 2, Mutation::Delete)
        .unwrap();
    let pane = "w1:p1".parse().unwrap();
    let workspace = "w1".parse().unwrap();
    store
        .send_message(workspace, pane, None, MessageKind::Brief, "retained")
        .unwrap();
    let db = from.db();
    for sql in [
        "UPDATE event_log SET op='remove'",
        "DELETE FROM event_log",
        "INSERT OR REPLACE INTO event_log SELECT * FROM event_log WHERE position=1",
    ] {
        assert!(db.execute(sql, []).is_err());
    }
    let mut restored = into.store();
    restored.restore_journal(&store).unwrap();
    assert!(restored.restore_journal(&store).is_err());
    assert_eq!(
        restored.resource(uid).unwrap(),
        store.resource(uid).unwrap()
    );
    assert!(matches!(
        restored.resource(gone.uid),
        Err(ResourceError::Missing)
    ));
    assert_eq!(
        restored
            .read_messages(workspace, pane, false, None)
            .unwrap(),
        store.read_messages(workspace, pane, false, None).unwrap()
    );
    assert_eq!(
        restored
            .commit_resource("agent", id, &origin, create(uid), Some(&origin))
            .unwrap(),
        receipt
    );
    let copy = into.db();
    for table in [
        "retired_resources",
        "changes",
        "resources",
        "effects",
        "outbox",
        "agent_messages",
    ] {
        assert_eq!(count(&copy, table), count(&db, table), "{table}");
    }
    restored.rebuild_projection().unwrap();
    assert_eq!(
        restored.resource(uid).unwrap(),
        store.resource(uid).unwrap()
    );
    assert_eq!(count(&copy, "outbox"), 1);
    assert_eq!(count(&copy, "changes"), 5);
    assert!(copy.execute("DELETE FROM event_log", []).is_err());
}

#[test]
fn existing_rows_and_grants_are_seeded_once_and_keep_their_ids() {
    let source = Fixture::new();
    let target = Fixture::new();
    for dir in [&source, &target] {
        let path = state_db_path(&dir.0);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = dir.db();
        db.execute_batch(
            "CREATE TABLE access_grants (
            id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,actor TEXT NOT NULL,
            writer INTEGER NOT NULL,state TEXT NOT NULL);",
        )
        .unwrap();
    }
    source
        .db()
        .execute_batch("INSERT INTO access_grants VALUES(77,'s2','worker',1,'revoking');")
        .unwrap();
    drop(source.store());
    let original = source.store();
    let db = source.db();
    assert_eq!(count(&db, "event_log"), 1);
    db.execute_batch("UPDATE access_grants SET state='revoked' WHERE id=77;")
        .unwrap();
    let mut copy = target.store();
    copy.restore_journal(&original).unwrap();
    let restored = target.db();
    let state: String = restored
        .query_row("SELECT state FROM access_grants WHERE id=77", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, "revoked");
    restored.execute_batch("INSERT INTO access_grants(session_id,actor,writer,state) VALUES('s3','next',0,'pending');").unwrap();
    assert_eq!(restored.last_insert_rowid(), 78);
}
