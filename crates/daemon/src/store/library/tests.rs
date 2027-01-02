use super::*;
use std::{fs, path::PathBuf};

const SOURCE: &str = include_str!("../../../../../tests/fixtures/flows/review.toml");

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("poimen-library-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let db = crate::store::state_db_path(&self.0);
        fs::remove_dir_all(db.parent().unwrap()).unwrap();
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn edit(name: &str, head: Option<&Entry>) -> Edit {
    Edit {
        name: name.into(),
        id: head.map(|e| e.id),
        base: head.map(|e| e.revision),
        tags: vec!["ci".into()],
        format: Format::Toml,
    }
}

#[test]
fn projections_recover_and_stale_writers_preserve_external_edits() {
    let root = TestDir::new();
    let dir = root.0.join(".poimen/patterns");
    let first = {
        let mut store = Store::open(&root.0).unwrap();
        store
            .library_save("project", &edit("daily", None), SOURCE)
            .unwrap()
    };
    let mut store = Store::open(&root.0).unwrap();
    store.library_discover("project", &dir).unwrap();
    let file = dir.join("daily.toml");
    assert_eq!(fs::read_to_string(&file).unwrap(), SOURCE);
    let external = format!("# edited in Git\n{SOURCE}");
    fs::write(&file, &external).unwrap();
    store
        .library_check_files("project", &dir, Some(first.id), Some("daily"))
        .unwrap();
    assert_eq!(
        store.library_save("project", &edit("daily", Some(&first)), SOURCE),
        Err("conflict")
    );
    let next = store.library_named("project", "daily").unwrap().unwrap();
    assert_eq!(next.parent, Some(first.revision));
    store.library_refresh("project", &dir).unwrap();
    assert_eq!(store.library_latest("project").unwrap(), next.sequence);
    assert_eq!(fs::read_to_string(&file).unwrap(), external);
    let Answer::Content { text, .. } = store
        .library_open("project", first.id, Some(first.revision), 0)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(text, SOURCE);
    assert!(matches!(
        store.library_open("user", first.id, None, 0),
        Err("not_found")
    ));
}

#[test]
fn pages_pin_a_snapshot_and_retention_protects_live_and_shared_content() {
    let root = TestDir::new();
    let dir = root.0.join("patterns");
    let mut store = Store::open(&root.0).unwrap();
    let first = store
        .library_save("user", &edit("one", None), SOURCE)
        .unwrap();
    let second = store
        .library_change(
            "user",
            first.id,
            first.revision,
            Change::Duplicate("two".into()),
        )
        .unwrap();
    assert_ne!(second.id, first.id);
    let Answer::Page {
        next: Some(cursor),
        entries: page,
        ..
    } = store
        .library_page("user", "reviewer", None, 1, false)
        .unwrap()
    else {
        panic!()
    };
    let after = store
        .library_change(
            "user",
            second.id,
            second.revision,
            Change::Rename("second".into()),
        )
        .unwrap();
    assert_eq!(after.id, second.id);
    let Answer::Page { entries, .. } = store
        .library_page("user", "reviewer", Some(cursor), 1, false)
        .unwrap()
    else {
        panic!()
    };
    let mut names = vec![page[0].name.clone(), entries[0].name.clone()];
    names.sort();
    assert_eq!(names, ["one", "two"]);
    let pinned = store
        .library_save(
            "user",
            &edit("pinned", None),
            &format!("# pinned\n{SOURCE}"),
        )
        .unwrap();
    let old = store
        .library_save(
            "user",
            &edit("garbage", None),
            &format!("# discard\n{SOURCE}"),
        )
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO flow_pins VALUES('run',?)",
            [pinned.revision.to_string()],
        )
        .unwrap();
    for e in [&first, &pinned, &old] {
        store
            .library_change("user", e.id, e.revision, Change::Delete)
            .unwrap();
    }
    store.library_flush("user", &dir, false).unwrap();
    store
        .conn
        .execute("UPDATE flow_revisions SET created_ms=0", [])
        .unwrap();
    store
        .conn
        .execute(
            "INSERT INTO flow_peer_cursors VALUES('user','laptop',0,?)",
            [now_ms() + 60_000],
        )
        .unwrap();
    assert!(matches!(
        store.library_storage("user", true).unwrap(),
        Answer::Storage {
            reclaimed_bytes: 0,
            ..
        }
    ));
    store
        .conn
        .execute("UPDATE flow_peer_cursors SET expires_ms=0", [])
        .unwrap();
    assert!(
        matches!(store.library_storage("user",true).unwrap(),Answer::Storage {reclaimed_bytes,..} if reclaimed_bytes==u64::from(old.length))
    );
    assert!(matches!(
        store.library_changes("user", first.sequence, 1),
        Err("cursor_expired")
    ));
    drop(store);
    let store = Store::open(&root.0).unwrap();
    assert!(
        store
            .library_open("user", pinned.id, Some(pinned.revision), 0)
            .is_ok()
    );
    assert!(store.library_open("user", after.id, None, 0).is_ok());
    assert!(matches!(
        store.library_open("user", old.id, Some(old.revision), 0),
        Err("not_found")
    ));
}

#[test]
fn storage_failure_and_project_quota_leave_the_previous_head_unchanged() {
    let root = TestDir::new();
    let mut store = Store::open(&root.0).unwrap();
    let first = store
        .library_save("user", &edit("daily", None), SOURCE)
        .unwrap();
    let next = format!("# {}\n{SOURCE}", "x".repeat(100_000));
    let config = poimen_config::resolve(
        Some((
            "schema_version = 1\n[flow]\nartifact_quota_bytes = 1024",
            "test.toml",
        )),
        None,
    )
    .unwrap()
    .config
    .flow;
    store.library_configure("user", config).unwrap();
    assert_eq!(
        store.library_save("user", &edit("daily", Some(&first)), &next),
        Err("quota_exceeded")
    );
    store.library_configure("user", Default::default()).unwrap();
    let pages: u64 = store
        .conn
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .unwrap();
    store
        .conn
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
    assert_eq!(
        store.library_save("user", &edit("daily", Some(&first)), &next),
        Err("storage_error")
    );
    drop(store);
    let store = Store::open(&root.0).unwrap();
    assert_eq!(
        store.library_named("user", "daily").unwrap().unwrap(),
        first
    );
}

#[test]
fn file_backed_results_survive_restart_until_the_last_run_releases_them() {
    use crate::store::patterns::Output;
    let root = TestDir::new();
    let mut store = Store::open(&root.0).unwrap();
    let flow = store
        .library_save("user", &edit("daily", None), SOURCE)
        .unwrap();
    let body = "s".repeat(7000);
    let mut output = Output {
        attempt_uid: Uuid::now_v7(),
        input_revision: "revision".into(),
        format: "text".into(),
        sha256: result_hash(&body),
        payload: body.clone(),
    };
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    for run in [first, second] {
        output.attempt_uid = Uuid::now_v7();
        store
            .conn
            .execute(
                "INSERT INTO flow_pins VALUES(?,?)",
                params![run.to_string(), flow.revision.to_string()],
            )
            .unwrap();
        let scope = outputs::stage(&store.conn, run, &output).unwrap().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO flow_output_refs VALUES(?,?,?,?)",
                params![
                    output.attempt_uid.to_string(),
                    scope,
                    output.sha256,
                    run.to_string()
                ],
            )
            .unwrap();
    }
    store
        .conn
        .execute("UPDATE flow_output_blobs SET last_used=0", [])
        .unwrap();
    store
        .conn
        .execute(
            "DELETE FROM flow_output_refs WHERE run=?",
            [first.to_string()],
        )
        .unwrap();
    assert!(matches!(
        store.library_storage("user", true).unwrap(),
        Answer::Storage {
            reclaimed_bytes: 0,
            ..
        }
    ));
    drop(store);
    let mut store = Store::open(&root.0).unwrap();
    assert_eq!(
        outputs::read(&store.conn, "user", &output.sha256).unwrap(),
        body
    );
    store
        .conn
        .execute(
            "DELETE FROM flow_output_refs WHERE run=?",
            [second.to_string()],
        )
        .unwrap();
    assert!(matches!(
        store.library_storage("user", true).unwrap(),
        Answer::Storage {
            reclaimed_bytes: 7000,
            ..
        }
    ));
    assert!(outputs::read(&store.conn, "user", &output.sha256).is_err());
}
