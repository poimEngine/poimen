use super::*;
use crate::{Store, state_db_path};
use poimen_domain::{
    resource::{Mutation, Spec},
    topology::{MachineId, WorkspaceId},
};
use poimen_sdk::watch::{Progress, View};
use serde_json::json;
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("watch-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(state_db_path(&self.0).parent().unwrap());
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn scope() -> Scope {
    Scope {
        origin: "local".into(),
        principal: "bob".into(),
        permission_epoch: 1,
        workspace: "w1".into(),
        kind: Some("Task".into()),
        target: Some("B".into()),
        phase: None,
        threads: false,
    }
}
fn spec(target: &str) -> Spec {
    Spec::from_iter([("target".into(), json!(target))])
}
fn create(db: &mut Store, target: &str, name: &str) -> Resource {
    db.create_resource(
        "Task".into(),
        MachineId::local(),
        WorkspaceId::new(1),
        name.into(),
        spec(target),
    )
    .unwrap()
}
fn cursor(page: Page) -> String {
    match page.next {
        Next::Watch(c) => c,
        _ => panic!("expected final cursor"),
    }
}

#[test]
fn slow_paged_list_does_not_pin_wal_and_delivers_interleaved_write_once_applied() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let s = scope();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    let mut ids = (0..101)
        .map(|_| create(&mut store, "B", "item").uid)
        .collect::<Vec<_>>();
    ids.sort();
    let first = reader.list(&s, None).unwrap();
    assert_eq!(first.items.len(), 100);
    let Next::Continue(token) = first.next else {
        panic!()
    };
    let uid = ids[100];
    store
        .change_resource(
            uid,
            &MachineId::local(),
            1,
            Mutation::ReplaceSpec(spec("C")),
        )
        .unwrap();
    let added = create(&mut store, "B", "late");
    let checkpoint = Connection::open(state_db_path(&dir.0)).unwrap();
    let busy: i64 = checkpoint
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(busy, 0);
    let last = reader.list(&s, Some(&token)).unwrap();
    assert_eq!(last.items.len(), 1);
    assert_eq!(last.items[0].uid, uid);
    assert_eq!(last.items[0].spec, spec("B"));
    let mark = cursor(last);
    let removed = reader.watch(&s, &mark).unwrap().unwrap();
    assert!(
        matches!(&removed.change,Change::Deleted{uid:id,resource_version:2} if id==&uid.to_string())
    );
    assert!(!serde_json::to_string(&removed).unwrap().contains("target"));
    let retry = reader.watch(&s, &mark).unwrap().unwrap();
    assert_eq!(removed.cursor, retry.cursor);
    let late = reader.watch(&s, &removed.cursor).unwrap().unwrap();
    assert!(matches!(late.change,Change::Added{resource} if resource==added));
    assert!(reader.watch(&s, &late.cursor).unwrap().is_none());
}

#[test]
fn sdk_discards_partial_list_and_replaces_after_expiry_and_restore() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let s = scope();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    let mut view = View::default();
    let row = create(&mut store, "B", &"a".repeat(34_000));
    create(&mut store, "B", &"ñ".repeat(17_000));
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Listing));
    assert!(view.rows().is_empty() && view.cursor().is_none());
    reader.pending.as_mut().unwrap().started -= LIFETIME;
    store
        .change_resource(
            row.uid,
            &MachineId::local(),
            1,
            Mutation::ReplaceSpec(spec("C")),
        )
        .unwrap();
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Relist));
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Replaced));
    assert_eq!(view.rows().len(), 1);
    assert!(!view.rows().contains_key(&row.uid.to_string()));
    store.rebuild_projection().unwrap();
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Relist));
    assert!(view.cursor().is_none());
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Replaced));
    let other = Fixture::new();
    let mut restored = other.open();
    restored.restore_journal(&store).unwrap();
    let mut restored_reader = restored.watch_reader(s.clone()).unwrap();
    assert_eq!(view.pull(&mut restored_reader, &s), Ok(Progress::Relist));
    assert_eq!(view.pull(&mut restored_reader, &s), Ok(Progress::Replaced));
    assert_eq!(view.rows().len(), 1);
}

#[test]
fn cursor_binds_identity_epoch_selector_and_origin_and_survives_normal_reopen() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let s = scope();
    create(&mut store, "B", "item");
    let mut view = View::default();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Replaced));
    let token = view.cursor().unwrap().to_owned();
    drop(store);
    let store = dir.open();
    let mut fresh = store.watch_reader(s.clone()).unwrap();
    assert!(fresh.watch(&s, &token).unwrap().is_none());
    let mut forged = token.clone();
    forged.replace_range(..16, "0000000000000000");
    assert_eq!(fresh.watch(&s, &forged).unwrap_err(), Error::CursorExpired);
    for other in [
        Scope {
            permission_epoch: 2,
            ..s.clone()
        },
        Scope {
            principal: "alice".into(),
            ..s.clone()
        },
        Scope {
            target: None,
            ..s.clone()
        },
        Scope {
            workspace: "w2".into(),
            ..s.clone()
        },
        Scope {
            origin: "remote".into(),
            ..s.clone()
        },
    ] {
        let mut other_reader = store.watch_reader(other.clone()).unwrap();
        assert_eq!(
            other_reader.watch(&other, &token).unwrap_err(),
            Error::CursorExpired
        );
    }
    let revoked = Scope {
        permission_epoch: 2,
        ..s.clone()
    };
    assert_eq!(view.pull(&mut reader, &revoked), Err(Error::Forbidden));
    assert!(view.rows().is_empty() && view.cursor().is_none());
    assert_eq!(reader.list(&s, None).unwrap_err(), Error::Forbidden);
}

#[test]
fn filtered_progress_stops_at_visible_write_and_heartbeat_never_advances() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let s = scope();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    let start = cursor(reader.list(&s, None).unwrap());
    for _ in 0..100 {
        create(&mut store, "C", "hidden");
    }
    let row = create(&mut store, "B", "visible");
    let mark = reader.watch(&s, &start).unwrap().unwrap();
    assert!(matches!(mark.change, Change::Bookmark));
    let visible = reader.watch(&s, &mark.cursor).unwrap().unwrap();
    assert!(matches!(visible.change,Change::Added{resource} if resource==row));
    reader.last_frame -= HEARTBEAT;
    let hb = reader.watch(&s, &visible.cursor).unwrap().unwrap();
    assert!(matches!(hb.change, Change::Heartbeat));
    assert_eq!(hb.cursor, visible.cursor);
    store
        .change_resource(row.uid, &MachineId::local(), 1, Mutation::RequestDeletion)
        .unwrap();
    store
        .change_resource(row.uid, &MachineId::local(), 2, Mutation::Delete)
        .unwrap();
    let modified = reader.watch(&s, &hb.cursor).unwrap().unwrap();
    assert!(matches!(modified.change, Change::Modified { .. }));
    assert!(matches!(
        reader.watch(&s, &modified.cursor).unwrap().unwrap().change,
        Change::Deleted {
            resource_version: 3,
            ..
        }
    ));
}

#[test]
fn oversized_document_never_advances_the_cursor() {
    let dir = Fixture::new();
    let mut store = dir.open();
    let s = scope();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    let start = cursor(reader.list(&s, None).unwrap());
    create(&mut store, "B", &"x".repeat(MAX_FRAME_LEN));
    assert_eq!(reader.watch(&s, &start).unwrap_err(), Error::TooLarge);
    assert_eq!(reader.list(&s, None).unwrap_err(), Error::TooLarge);
}

#[test]
fn each_read_only_watch_connection_uses_the_writer_timeout() {
    let dir = Fixture::new();
    let store = dir.open();
    let timeout = |conn: &Connection| {
        conn.pragma_query_value(None, "busy_timeout", |row| row.get::<_, u64>(0))
            .unwrap()
    };
    for _ in 0..2 {
        let reader = store.watch_reader(scope()).unwrap();
        assert_eq!(timeout(&reader.db), 2500);
        assert!(reader.db.is_readonly(rusqlite::DatabaseName::Main).unwrap());
    }
}
