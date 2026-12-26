use super::*;
use crate::{PeerReads, Store, state_db_path};
use poimen_domain::{
    resource::{Mutation, Spec},
    topology::{MachineId, WorkspaceId},
};
use poimen_sdk::watch::{Change, Frame, Next, Page};
use serde_json::json;
use std::{fs, path::PathBuf, sync::Mutex};
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("poimen-proj-{tag}-{}", Uuid::now_v7()));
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

fn scope(origin: &str, principal: &str, epoch: u64) -> Scope {
    Scope {
        origin: origin.into(),
        principal: principal.into(),
        permission_epoch: epoch,
        workspace: "w1".into(),
        kind: Some("Task".into()),
        target: None,
        phase: None,
        threads: false,
    }
}

fn create_task(store: &mut Store, origin: &str, name: &str, target: &str) -> Resource {
    store
        .create_resource(
            "Task".into(),
            MachineId::parse(origin).unwrap(),
            WorkspaceId::new(1),
            name.into(),
            Spec::from_iter([("target".into(), json!(target))]),
        )
        .unwrap()
}

#[test]
fn two_clients_converge_after_dropped_events_and_expired_cursor_without_gaps() {
    let dir = Fixture::new("converge");
    let mut store = dir.open();
    let s = scope("machine-a", "op", 1);
    let mut r1 = store.watch_reader(s.clone()).unwrap();
    let mut r2 = store.watch_reader(s.clone()).unwrap();

    let first = create_task(&mut store, "machine-a", "t1", "B");
    let second = create_task(&mut store, "machine-a", "t2", "B");

    let mut c1 = UnifiedProjection::new();
    let mut c2 = UnifiedProjection::new();
    assert_eq!(c1.sync_origin(&mut r1, &s, 16).unwrap().replaced, 1);
    assert_eq!(c2.sync_origin(&mut r2, &s, 16).unwrap().replaced, 1);
    assert_eq!(c1.snapshot(), c2.snapshot());
    let old_cursor = c2.cursor("machine-a").unwrap().to_owned();

    // Mutate, add, and delete while c1 stays live and c2 lags across compaction.
    store
        .change_resource(
            first.uid,
            &MachineId::parse("machine-a").unwrap(),
            1,
            Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!("C"))])),
        )
        .unwrap();
    let third = create_task(&mut store, "machine-a", "t3", "B");
    assert_eq!(c1.sync_origin(&mut r1, &s, 16).unwrap().changed.len(), 2);

    // Compact / rebuild projection so c2's old cursor expires (A14).
    store.rebuild_projection().unwrap();
    let fourth = create_task(&mut store, "machine-a", "t4", "B");
    store
        .change_resource(
            second.uid,
            &MachineId::parse("machine-a").unwrap(),
            1,
            Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!("D"))])),
        )
        .unwrap();

    // Both clients recover from the rebuild, relist, and consume post-rebuild Watch events.
    let rep1 = c1.sync_origin(&mut r1, &s, 32).unwrap();
    let rep2 = c2.sync_origin(&mut r2, &s, 32).unwrap();
    assert!(rep1.idle && rep2.idle);
    assert!(rep2.relists >= 1 && rep2.replaced >= 1, "{rep2:?}");
    assert_ne!(c2.cursor("machine-a").unwrap(), old_cursor);
    assert_eq!(c1.snapshot(), c2.snapshot());
    assert_eq!(c2.view().len(), 4);

    // Subsequent Watch changes arrive without gaps on both clients.
    let fifth = create_task(&mut store, "machine-a", "t5", "B");
    let post1 = c1.sync_origin(&mut r1, &s, 16).unwrap();
    let post2 = c2.sync_origin(&mut r2, &s, 16).unwrap();
    assert_eq!(post1.relists, 0);
    assert_eq!(post2.relists, 0);
    assert_eq!(
        post2.changed,
        vec![ResourceKey::new("machine-a", fifth.uid.to_string())]
    );
    assert_eq!(c1.snapshot(), c2.snapshot());
    assert!(c2.get("machine-a", &third.uid.to_string()).is_some());
    assert!(c2.get("machine-a", &fourth.uid.to_string()).is_some());
    assert!(c2.get("machine-a", &fifth.uid.to_string()).is_some());
}

#[test]
fn equal_sequences_and_uids_across_two_origins_never_collide() {
    // Two independent stores both start at seq=0 and emit seq=1,2,3.
    let dir_a = Fixture::new("origin-a");
    let dir_b = Fixture::new("origin-b");
    let mut store_a = dir_a.open();
    let mut store_b = dir_b.open();
    let sa = scope("machine-a", "op", 1);
    let sb = scope("machine-b", "op", 1);
    let mut ra = store_a.watch_reader(sa.clone()).unwrap();
    let mut rb = store_b.watch_reader(sb.clone()).unwrap();

    let a1 = create_task(&mut store_a, "machine-a", "alpha-1", "B");
    let a2 = create_task(&mut store_a, "machine-a", "alpha-2", "B");
    let b1 = create_task(&mut store_b, "machine-b", "beta-1", "A");
    let b2 = create_task(&mut store_b, "machine-b", "beta-2", "A");

    let mut proj = UnifiedProjection::new();
    proj.sync_origin(&mut ra, &sa, 16).unwrap();
    proj.sync_origin(&mut rb, &sb, 16).unwrap();
    assert_eq!(proj.view().len(), 4);
    assert_ne!(proj.cursor("machine-a"), proj.cursor("machine-b"));
    assert_eq!(
        proj.get("machine-a", &a1.uid.to_string()).unwrap().name,
        "alpha-1"
    );
    assert_eq!(
        proj.get("machine-b", &b1.uid.to_string()).unwrap().name,
        "beta-1"
    );

    // Mutating seq=3 on both origins independently keeps both intact.
    store_a
        .change_resource(
            a2.uid,
            &MachineId::parse("machine-a").unwrap(),
            1,
            Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!("Z"))])),
        )
        .unwrap();
    store_b
        .change_resource(
            b2.uid,
            &MachineId::parse("machine-b").unwrap(),
            1,
            Mutation::ReplaceSpec(Spec::from_iter([("target".into(), json!("Y"))])),
        )
        .unwrap();
    proj.sync_origin(&mut ra, &sa, 16).unwrap();
    proj.sync_origin(&mut rb, &sb, 16).unwrap();
    assert_eq!(
        proj.get("machine-a", &a2.uid.to_string()).unwrap().spec["target"],
        json!("Z")
    );
    assert_eq!(
        proj.get("machine-b", &b2.uid.to_string()).unwrap().spec["target"],
        json!("Y")
    );

    // Even if two origins emitted the exact same resource UID, keys stay isolated by origin.
    struct StaticSource(Option<Resource>);
    impl Source for StaticSource {
        fn list(&mut self, _: &Scope, _: Option<&str>) -> Result<Page, Error> {
            Ok(Page {
                items: self.0.clone().into_iter().collect(),
                next: Next::Watch("c-1".into()),
            })
        }
        fn watch(&mut self, _: &Scope, _: &str) -> Result<Option<Frame>, Error> {
            Ok(None)
        }
    }
    let shared_uid = a1.uid;
    let mut item_a = a1.clone();
    item_a.name = "from-a".into();
    let mut item_b = a1;
    item_b.owner_machine = "machine-b".into();
    item_b.name = "from-b".into();
    let mut same_uid_proj = UnifiedProjection::new();
    same_uid_proj
        .sync_origin(&mut StaticSource(Some(item_a)), &sa, 8)
        .unwrap();
    same_uid_proj
        .sync_origin(&mut StaticSource(Some(item_b)), &sb, 8)
        .unwrap();
    assert_eq!(same_uid_proj.view().len(), 2);
    assert_eq!(same_uid_proj.snapshot().len(), 2);
    assert_eq!(
        same_uid_proj
            .get("machine-a", &shared_uid.to_string())
            .unwrap()
            .name,
        "from-a"
    );
    assert_eq!(
        same_uid_proj
            .get("machine-b", &shared_uid.to_string())
            .unwrap()
            .name,
        "from-b"
    );
}

#[test]
fn revoking_remote_origin_purges_only_its_projection_while_keeping_local_intact() {
    const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let dir_local = Fixture::new("local");
    let dir_remote = Fixture::new("remote");
    let mut local_store = dir_local.open();
    let remote_store = Mutex::new(dir_remote.open());

    let local_item = create_task(&mut local_store, "local", "local-job", "local");
    let remote_item = {
        let mut guard = remote_store.lock().unwrap();
        guard.grant_peer(PEER_A, "w1", &["Task".into()]).unwrap();
        create_task(&mut guard, "machine-b", "remote-job", "local")
    };

    let local_scope = scope("local", "op", 1);
    let mut local_reader = local_store.watch_reader(local_scope.clone()).unwrap();
    let mut peer_reads = PeerReads::new("machine-b");
    let remote_scope = scope("machine-b", PEER_A, 1);

    let mut proj = UnifiedProjection::new();
    proj.sync_origin(&mut local_reader, &local_scope, 16)
        .unwrap();
    {
        let mut remote_source = PeerSource::new(|op| peer_reads.handle(&remote_store, PEER_A, op));
        proj.sync_origin(&mut remote_source, &remote_scope, 16)
            .unwrap();
    }
    assert_eq!(proj.view().len(), 2);
    assert!(proj.get("local", &local_item.uid.to_string()).is_some());
    assert!(
        proj.get("machine-b", &remote_item.uid.to_string())
            .is_some()
    );

    // Remote revokes PEER_A's grant: next sync returns Forbidden and purges machine-b completely.
    remote_store
        .lock()
        .unwrap()
        .revoke_peer(PEER_A, None)
        .unwrap();
    {
        let mut remote_source = PeerSource::new(|op| peer_reads.handle(&remote_store, PEER_A, op));
        assert_eq!(
            proj.sync_origin(&mut remote_source, &remote_scope, 16),
            Err(Error::Forbidden)
        );
    }
    assert!(proj.view().origin_rows("machine-b").is_none());
    assert!(proj.cursor("machine-b").is_none());
    assert!(
        proj.get("machine-b", &remote_item.uid.to_string())
            .is_none()
    );
    // Local origin remains intact and keeps receiving changes.
    assert_eq!(proj.view().len(), 1);
    assert!(proj.get("local", &local_item.uid.to_string()).is_some());
    let local_item2 = create_task(&mut local_store, "local", "local-job-2", "local");
    proj.sync_origin(&mut local_reader, &local_scope, 16)
        .unwrap();
    assert_eq!(proj.view().len(), 2);
    assert!(proj.get("local", &local_item2.uid.to_string()).is_some());
}

#[test]
fn out_of_scope_event_from_untrusted_source_purges_origin_and_refuses_leak() {
    struct LeakySource {
        listed: bool,
        good: Resource,
        foreign: Resource,
    }
    impl Source for LeakySource {
        fn list(&mut self, _: &Scope, _: Option<&str>) -> Result<Page, Error> {
            self.listed = true;
            Ok(Page {
                items: vec![self.good.clone()],
                next: Next::Watch("c-1".into()),
            })
        }
        fn watch(&mut self, _: &Scope, _: &str) -> Result<Option<Frame>, Error> {
            Ok(Some(Frame {
                cursor: "c-2".into(),
                change: Change::Added {
                    resource: self.foreign.clone(),
                },
            }))
        }
    }

    let dir = Fixture::new("leaky");
    let mut store = dir.open();
    let good = create_task(&mut store, "machine-b", "allowed", "A");
    let mut foreign = create_task(&mut store, "machine-c", "secret", "A");
    foreign.workspace = "w2".into();

    let s = scope("machine-b", "op", 1);
    let mut src = LeakySource {
        listed: false,
        good,
        foreign,
    };
    let mut proj = UnifiedProjection::new();
    // First pull loads the initial snapshot.
    assert_eq!(proj.pull_one(&mut src, &s), Ok(UnifiedProgress::Replaced));
    assert_eq!(proj.view().len(), 1);
    // Next pull delivers an out-of-scope resource: must fail Forbidden and purge machine-b.
    assert_eq!(proj.pull_one(&mut src, &s), Err(Error::Forbidden));
    assert!(proj.view().is_empty());
    assert!(proj.cursor("machine-b").is_none());
}
