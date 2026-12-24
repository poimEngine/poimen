use poimen_daemon::{
    Store,
    controllers::{Controller, Outcome, Poll},
    state_db_path,
    watch::{Error, Scope},
};
use poimen_domain::{
    resource::{Mutation, Spec},
    topology::{MachineId, WorkspaceId},
};
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("control-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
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
        principal: "controller".into(),
        permission_epoch: 1,
        workspace: "w1".into(),
        kind: Some("Task".into()),
        target: None,
        phase: None,
        threads: false,
    }
}
fn create(db: &mut Store) -> Uuid {
    db.create_resource(
        "Task".into(),
        MachineId::local(),
        WorkspaceId::new(1),
        "test".into(),
        Spec::new(),
    )
    .unwrap()
    .uid
}

#[test]
fn concurrent_change_is_read_again_without_two_jobs_for_the_same_uid() {
    let dir = Fixture::new();
    let mut store = Store::open(&dir.0).unwrap();
    let uid = create(&mut store);
    let s = scope();
    let now = Instant::now();
    let mut control = Controller::new(s.clone(), now);
    let mut reader = store.watch_reader(s.clone()).unwrap();
    assert_eq!(control.poll(&mut reader, &s, now), Ok(Poll::Progress));
    for _ in 0..100 {
        assert!(control.signal(uid));
    }
    let first = control.begin(&store, &s, now).unwrap().unwrap();
    assert_eq!(first.resource().unwrap().resource_version, 1);
    let change = Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!("B"))]));
    store
        .change_resource(uid, &MachineId::local(), 1, change)
        .unwrap();
    assert_eq!(control.poll(&mut reader, &s, now), Ok(Poll::Progress));
    assert!(control.begin(&store, &s, now).unwrap().is_none());
    assert!(control.finish(first, Outcome::Converged, now));
    let second = control.begin(&store, &s, now).unwrap().unwrap();
    assert_eq!(second.resource().unwrap().resource_version, 2);
    assert!(control.finish(second, Outcome::Converged, now));
    assert_eq!(control.poll(&mut reader, &s, now), Ok(Poll::Idle));
    assert_eq!(control.pending(), 0);
}

#[test]
fn overflow_relists_4097_resources_without_losing_the_last_key() {
    let dir = Fixture::new();
    let mut store = Store::open(&dir.0).unwrap();
    let s = scope();
    let now = Instant::now();
    let mut control = Controller::new(s.clone(), now);
    let mut reader = store.watch_reader(s.clone()).unwrap();
    assert_eq!(control.poll(&mut reader, &s, now), Ok(Poll::Progress));
    let mut ids = (0..4097).map(|_| create(&mut store)).collect::<Vec<_>>();
    ids.sort();
    for uid in &ids[..4096] {
        assert!(control.signal(*uid));
    }
    assert!(control.signal(ids[0]));
    assert!(!control.signal(ids[4096]));
    assert_eq!(control.pending(), 4096);
    assert_eq!(control.poll(&mut reader, &s, now), Ok(Poll::Backpressure));
    let mut last_seen = false;
    let mut pages = 0;
    for _ in 0..100 {
        while let Some(job) = control.begin(&store, &s, now).unwrap() {
            if job.uid() == ids[4096] {
                assert!(job.resource().is_some());
                last_seen = true;
            }
            assert!(control.finish(job, Outcome::Converged, now));
        }
        match control.poll(&mut reader, &s, now).unwrap() {
            Poll::Idle => break,
            Poll::Progress => pages += 1,
            other => panic!("unexpected {other:?}"),
        }
        assert!(control.pending() <= 4096);
    }
    assert_eq!(pages, 41);
    assert!(last_seen);
    assert_eq!(control.pending(), 0);
}

#[test]
fn review_recovery_and_revocation_do_not_reuse_stale_work() {
    let dir = Fixture::new();
    let mut store = Store::open(&dir.0).unwrap();
    let uid = create(&mut store);
    let s = scope();
    let now = Instant::now();
    let mut control = Controller::new(s.clone(), now);
    let mut reader = store.watch_reader(s.clone()).unwrap();
    control.poll(&mut reader, &s, now).unwrap();
    let job = control.begin(&store, &s, now).unwrap().unwrap();
    control.finish(job, Outcome::Converged, now);
    let due = control.next_review();
    assert!((Duration::from_secs(60)..=Duration::from_secs(63)).contains(&(due - now)));
    assert_eq!(control.poll(&mut reader, &s, due), Ok(Poll::Progress));
    let check = control.begin(&store, &s, due).unwrap().unwrap();
    assert_eq!(check.uid(), uid);
    control.finish(check, Outcome::Converged, due);
    store.rebuild_projection().unwrap();
    assert_eq!(control.poll(&mut reader, &s, due), Ok(Poll::Relist));
    assert_eq!(control.poll(&mut reader, &s, due), Ok(Poll::Progress));
    let running = control.begin(&store, &s, due).unwrap().unwrap();
    let revoked = Scope {
        permission_epoch: 2,
        ..s.clone()
    };
    assert_eq!(
        control.poll(&mut reader, &revoked, due),
        Err(Error::Forbidden)
    );
    assert!(!control.finish(running, Outcome::Transient, due));
    assert!(!control.signal(uid));
    assert_eq!(control.pending(), 0);
    assert_eq!(
        control.begin(&store, &s, due).unwrap_err(),
        Error::Forbidden
    );
}
