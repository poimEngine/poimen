//! Peer grants (P11a): what a remote machine may observe, and how fast it loses it.
use super::*;
use crate::store::peers::{Denied, PeerDenied};
use crate::{Store, state_db_path};
use poimen_domain::{
    resource::Spec,
    topology::{MachineId, WorkspaceId},
};
use poimen_protocol::v2::Selector;
use poimen_sdk::watch::{Progress, View};
use serde_json::json;
use std::{fs, path::PathBuf};

const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("peers-{}", Uuid::now_v7()));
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

fn make(db: &mut Store, kind: &str, name: &str) {
    db.create_resource(
        kind.into(),
        MachineId::local(),
        WorkspaceId::new(1),
        name.into(),
        Spec::from_iter([("target".into(), json!("x"))]),
    )
    .unwrap();
}

fn select(kind: Option<&str>) -> Selector {
    Selector {
        workspace: "w1".into(),
        kind: kind.map(str::to_owned),
        ..Default::default()
    }
}

fn kinds(list: &[&str]) -> Vec<String> {
    list.iter().map(|k| k.to_string()).collect()
}

fn scope(store: &Store, peer: &str, kind: Option<&str>) -> Result<Scope, Denied> {
    store
        .peer_scope(peer, "local", &select(kind))
        .map_err(|e| match e {
            PeerDenied::Denied(d) => d,
            PeerDenied::Store(e) => panic!("{e}"),
        })
}

#[test]
fn a_grant_decides_the_scope_and_a_peer_can_only_narrow_it() {
    let dir = Fixture::new();
    let store = dir.open();
    assert_eq!(scope(&store, B, Some("Task")), Err(Denied::NoGrant));
    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    assert!(scope(&store, B, Some("Task")).is_ok());
    // A kind outside the grant, or no kind at all (which would mean every kind), is refused.
    assert_eq!(scope(&store, B, Some("Run")), Err(Denied::Kind));
    assert_eq!(scope(&store, B, None), Err(Denied::Kind));
    assert_eq!(scope(&store, C, Some("Task")), Err(Denied::NoGrant));
    let other = store.peer_scope(
        B,
        "local",
        &Selector {
            workspace: "w2".into(),
            ..Default::default()
        },
    );
    assert!(matches!(other, Err(PeerDenied::Denied(Denied::NoGrant))));
    // A grant with no kinds covers the whole workspace.
    store.grant_peer(C, "w1", &[]).unwrap();
    assert!(scope(&store, C, None).is_ok() && scope(&store, C, Some("Run")).is_ok());
}

#[test]
fn terminals_are_only_seen_by_a_peer_whose_grant_names_them() {
    let dir = Fixture::new();
    let mut store = dir.open();
    make(&mut store, "Task", "one");
    make(&mut store, "Session", "s1");
    store.grant_peer(B, "w1", &[]).unwrap();
    assert_eq!(scope(&store, B, Some("Session")), Err(Denied::Kind));
    let every = scope(&store, B, None).unwrap();
    let mut reader = store.watch_reader(every.clone()).unwrap();
    let mut view = View::default();
    assert_eq!(view.pull(&mut reader, &every), Ok(Progress::Replaced));
    let names = |v: &View| {
        v.rows()
            .values()
            .map(|r| r.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&view), ["one"]);
    // Neither in the list nor among the changes.
    make(&mut store, "Session", "s2");
    make(&mut store, "Task", "two");
    while view.pull(&mut reader, &every).unwrap() != Progress::Idle {}
    let mut seen = names(&view);
    seen.sort();
    assert_eq!(seen, ["one", "two"]);

    store.grant_peer(B, "w1", &kinds(&["Session"])).unwrap();
    let named = scope(&store, B, Some("Session")).unwrap();
    let mut reader = store.watch_reader(named.clone()).unwrap();
    let mut view = View::default();
    assert_eq!(view.pull(&mut reader, &named), Ok(Progress::Replaced));
    assert_eq!(view.rows().len(), 2);
}

#[test]
fn a_cursor_made_for_one_peer_fails_for_another() {
    let dir = Fixture::new();
    let mut store = dir.open();
    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    store.grant_peer(C, "w1", &kinds(&["Task"])).unwrap();
    make(&mut store, "Task", "one");
    let b = scope(&store, B, Some("Task")).unwrap();
    let c = scope(&store, C, Some("Task")).unwrap();
    let mut b_reader = store.watch_reader(b.clone()).unwrap();
    let mut view = View::default();
    assert_eq!(view.pull(&mut b_reader, &b), Ok(Progress::Replaced));
    let token = view.cursor().unwrap().to_owned();
    let mut c_reader = store.watch_reader(c.clone()).unwrap();
    assert_eq!(
        c_reader.watch(&c, &token).unwrap_err(),
        Error::CursorExpired
    );
    assert!(b_reader.watch(&b, &token).unwrap().is_none());
}

#[test]
fn revoking_observe_removes_the_view_at_once() {
    let dir = Fixture::new();
    let mut store = dir.open();
    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    make(&mut store, "Task", "one");
    let s = scope(&store, B, Some("Task")).unwrap();
    let mut reader = store.watch_reader(s.clone()).unwrap();
    let mut view = View::default();
    assert_eq!(view.pull(&mut reader, &s), Ok(Progress::Replaced));
    let token = view.cursor().unwrap().to_owned();
    assert_eq!(view.rows().len(), 1);

    assert_eq!(store.revoke_peer(B, Some("w1")).unwrap(), 1);
    // The peer can no longer obtain a scope...
    assert_eq!(scope(&store, B, Some("Task")), Err(Denied::NoGrant));
    // ...and a reader it already holds stops answering as soon as the epoch moves.
    let now = Scope {
        permission_epoch: store.peer_epoch().unwrap(),
        ..s.clone()
    };
    assert_eq!(view.pull(&mut reader, &now), Err(Error::Forbidden));
    assert!(view.rows().is_empty() && view.cursor().is_none());
    assert_eq!(reader.list(&now, None).unwrap_err(), Error::Forbidden);
    // The old cursor does not work from a fresh reader either.
    let mut fresh = store.watch_reader(now.clone()).unwrap();
    assert_eq!(fresh.watch(&now, &token).unwrap_err(), Error::CursorExpired);
}

#[test]
fn narrowing_a_grant_never_exposes_new_restricted_content() {
    let dir = Fixture::new();
    let mut store = dir.open();
    store.grant_peer(B, "w1", &kinds(&["Task", "Run"])).unwrap();
    make(&mut store, "Run", "run-before");
    let wide = scope(&store, B, Some("Run")).unwrap();
    let mut wide_reader = store.watch_reader(wide.clone()).unwrap();
    let mut view = View::default();
    assert_eq!(view.pull(&mut wide_reader, &wide), Ok(Progress::Replaced));
    assert_eq!(view.rows().len(), 1);

    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    make(&mut store, "Run", "run-after");
    make(&mut store, "Task", "task-after");
    // The reader that saw Run is cut off, and Run can no longer be requested.
    let moved = Scope {
        permission_epoch: store.peer_epoch().unwrap(),
        ..wide.clone()
    };
    assert_eq!(view.pull(&mut wide_reader, &moved), Err(Error::Forbidden));
    assert_eq!(scope(&store, B, Some("Run")), Err(Denied::Kind));
    // What remains is Task only, and no Run document reaches it.
    let narrow = scope(&store, B, Some("Task")).unwrap();
    let mut reader = store.watch_reader(narrow.clone()).unwrap();
    let mut fresh = View::default();
    assert_eq!(fresh.pull(&mut reader, &narrow), Ok(Progress::Replaced));
    assert_eq!(fresh.rows().len(), 1);
    assert!(fresh.rows().iter().all(|(_, r)| r.kind == "Task"));
}

#[test]
fn grants_and_a_never_decreasing_epoch_survive_a_restart() {
    let dir = Fixture::new();
    let store = dir.open();
    let first = store.peer_epoch().unwrap();
    store.grant_peer(B, "w1", &kinds(&["Task", "Run"])).unwrap();
    store.revoke_peer(C, None).unwrap(); // nothing to remove, still moves the epoch
    let after = store.peer_epoch().unwrap();
    assert!(after > first + 1);
    drop(store);
    let store = dir.open();
    assert_eq!(store.peer_epoch().unwrap(), after);
    let grants = store.peer_grants(B).unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].kinds, kinds(&["Run", "Task"]));
    store.revoke_peer(B, None).unwrap();
    drop(store);
    let store = dir.open();
    assert!(store.peer_grants(B).unwrap().is_empty());
    assert!(store.peer_epoch().unwrap() > after);
}

#[test]
fn invalid_grants_are_refused_and_change_nothing() {
    let dir = Fixture::new();
    let store = dir.open();
    let epoch = store.peer_epoch().unwrap();
    for (peer, ws, k) in [
        ("short", "w1", vec![]),
        (&B.to_uppercase()[..], "w1", vec![]),
        (B, "", vec![]),
        (B, "w 1", vec![]),
        (B, "w1", kinds(&["bad kind"])),
    ] {
        let err = store.grant_peer(peer, ws, &k).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidInput,
            "{peer} {ws} {k:?}"
        );
    }
    assert_eq!(store.peer_epoch().unwrap(), epoch);
    assert!(store.peer_grants(B).unwrap().is_empty());
}

#[test]
fn terminal_access_is_its_own_grant_and_never_opens_the_reads() {
    use poimen_protocol::terminal::Access;
    let dir = Fixture::new();
    let store = dir.open();
    assert_eq!(store.peer_terminal_access(B, "w1").unwrap(), None);
    assert!(!store.peer_has_access(B).unwrap());

    let before = store.peer_epoch().unwrap();
    store
        .set_peer_terminals(B, "w1", Some(Access::Observe))
        .unwrap();
    assert!(store.peer_epoch().unwrap() > before, "the epoch must move");
    assert_eq!(
        store.peer_terminal_access(B, "w1").unwrap(),
        Some(Access::Observe)
    );
    // Another workspace and another peer have nothing.
    assert_eq!(store.peer_terminal_access(B, "w2").unwrap(), None);
    assert_eq!(store.peer_terminal_access(C, "w1").unwrap(), None);
    // Watching terminals is not reading resources: the read path still says no grant.
    assert_eq!(scope(&store, B, Some("Task")), Err(Denied::NoGrant));
    assert!(store.peer_has_access(B).unwrap());
    assert_eq!(store.peers_with_access().unwrap(), vec![B.to_string()]);

    // The listing shows the terminal-only row without claiming it can read.
    let rows = store.peer_access_rows(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].reads.clone(), rows[0].terminals),
        (None, Some(Access::Observe))
    );

    // Typing replaces watching, and both grants of one workspace share a row.
    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    store
        .set_peer_terminals(B, "w1", Some(Access::Write))
        .unwrap();
    let rows = store.peer_access_rows(Some(B)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].reads.clone(), rows[0].terminals),
        (Some(kinds(&["Task"])), Some(Access::Write))
    );

    // Taking one back leaves the other; revoking the peer takes both and moves the epoch.
    store.set_peer_terminals(B, "w1", None).unwrap();
    assert_eq!(store.peer_terminal_access(B, "w1").unwrap(), None);
    assert!(scope(&store, B, Some("Task")).is_ok());
    store
        .set_peer_terminals(B, "w1", Some(Access::Write))
        .unwrap();
    let before = store.peer_epoch().unwrap();
    assert_eq!(store.revoke_peer(B, None).unwrap(), 2);
    assert!(store.peer_epoch().unwrap() > before);
    assert_eq!(store.peer_terminal_access(B, "w1").unwrap(), None);
    assert!(!store.peer_has_access(B).unwrap());

    // Bad input is refused and stores nothing.
    for (peer, workspace) in [("short", "w1"), (B, "bad workspace")] {
        assert!(
            store
                .set_peer_terminals(peer, workspace, Some(Access::Write))
                .is_err()
        );
    }
    assert!(store.peer_access_rows(None).unwrap().is_empty());
}

#[test]
fn ssh_is_its_own_grant_apart_from_reads_and_terminals() {
    let dir = Fixture::new();
    let store = dir.open();
    assert!(!store.peer_ssh(B).unwrap());
    let before = store.peer_epoch().unwrap();
    store.set_peer_ssh(B, true).unwrap();
    assert!(store.peer_epoch().unwrap() > before, "the epoch must move");
    assert!(store.peer_ssh(B).unwrap());
    // It admits the machine but opens no read, and other peers have nothing.
    assert!(store.peer_has_access(B).unwrap());
    assert_eq!(store.peers_with_access().unwrap(), vec![B.to_string()]);
    assert_eq!(scope(&store, B, Some("Task")), Err(Denied::NoGrant));
    assert!(!store.peer_ssh(C).unwrap());
    assert_eq!(store.peer_ssh_all(None).unwrap(), vec![B.to_string()]);
    assert!(store.peer_ssh_all(Some(C)).unwrap().is_empty());

    // Taking back one workspace does not touch it; taking everything back does.
    store.grant_peer(B, "w1", &kinds(&["Task"])).unwrap();
    store.revoke_peer(B, Some("w1")).unwrap();
    assert!(store.peer_ssh(B).unwrap());
    let before = store.peer_epoch().unwrap();
    assert_eq!(store.revoke_peer(B, None).unwrap(), 1);
    assert!(store.peer_epoch().unwrap() > before);
    assert!(!store.peer_ssh(B).unwrap() && !store.peer_has_access(B).unwrap());

    // Switching it off moves the epoch too; bad input stores nothing.
    store.set_peer_ssh(B, true).unwrap();
    let before = store.peer_epoch().unwrap();
    store.set_peer_ssh(B, false).unwrap();
    assert!(store.peer_epoch().unwrap() > before && !store.peer_ssh(B).unwrap());
    assert!(store.set_peer_ssh("short", true).is_err());
    assert!(store.peer_ssh_all(None).unwrap().is_empty());
}
