//! Answers read requests from remote machines (P12, #155). Nothing here mutates state: the
//! operations are `list_resources`, `get_resource`, `watch` (one read, no waiting) and
//! `cancel_watch`. Every read runs under the scope that `Store::peer_scope` derives from the peer's
//! grant (#154), so a peer sees only what it was granted and loses it as soon as the grant moves.
use crate::PeerDenied;
use crate::store::Store;
use crate::watch::{self, Reader, Scope, Source};
use poimen_protocol::v2::{Operation, Reply, Selector};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

/// Open readers kept per peer, so a paged list can continue. The oldest goes first.
const READERS_PER_PEER: usize = 4;

pub struct PeerReads {
    origin: String,
    readers: HashMap<String, Vec<(Scope, Reader)>>,
}

fn error(code: &str, message: &str) -> Reply {
    Reply::Error {
        code: code.into(),
        message: message.into(),
        decision: None,
    }
}

fn map_read(err: watch::Error) -> Reply {
    match err {
        watch::Error::Forbidden => error("forbidden", "access withdrawn"),
        watch::Error::CursorExpired => error("cursor_expired", "cursor expired"),
        watch::Error::TooLarge => error("frame_too_large", "a document does not fit in a frame"),
        watch::Error::Storage | watch::Error::InvalidDocument => {
            error("internal", "internal error")
        }
    }
}

fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}

impl PeerReads {
    /// `origin` is this machine's id: peers only read what this machine owns.
    pub fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_owned(),
            readers: HashMap::new(),
        }
    }

    /// Serve one read from `peer`. Anything that is not a read is refused.
    pub fn handle(&mut self, store: &Mutex<Store>, peer: &str, operation: Operation) -> Reply {
        match operation {
            Operation::ListResources {
                selector,
                continuation,
            } => self.read(store, peer, selector, |reader, scope| {
                reader
                    .list(scope, continuation.as_deref())
                    .map(|page| Reply::Resources { page })
            }),
            Operation::Watch {
                selector, cursor, ..
            } => self.read(store, peer, selector, |reader, scope| {
                reader
                    .watch(scope, &cursor)
                    .map(|frame| Reply::Watched { frame })
            }),
            Operation::GetResource { workspace, uid } => self.get(store, peer, workspace, uid),
            Operation::CancelWatch { .. } => Reply::WatchCancelled { found: false },
            _ => error("unsupported_capability", "method not available to a peer"),
        }
    }

    fn read(
        &mut self,
        store: &Mutex<Store>,
        peer: &str,
        selector: Selector,
        run: impl FnOnce(&mut Reader, &Scope) -> Result<Reply, watch::Error>,
    ) -> Reply {
        let scope = match lock(store).peer_scope(peer, &self.origin, &selector) {
            Ok(scope) => scope,
            Err(PeerDenied::Denied(_)) => return error("forbidden", "no access to this selection"),
            Err(PeerDenied::Store(_)) => return error("internal", "internal error"),
        };
        let slots = self.readers.entry(peer.to_owned()).or_default();
        // A reader made under an older epoch can never answer again: drop it.
        slots.retain(|(s, _)| s.permission_epoch == scope.permission_epoch);
        let at = match slots.iter().position(|(s, _)| s == &scope) {
            Some(at) => at,
            None => {
                let reader = match lock(store).watch_reader(scope.clone()) {
                    Ok(reader) => reader,
                    Err(e) => return map_read(e),
                };
                if slots.len() >= READERS_PER_PEER {
                    slots.remove(0);
                }
                slots.push((scope, reader));
                slots.len() - 1
            }
        };
        let (scope, reader) = &mut slots[at];
        run(reader, scope).unwrap_or_else(map_read)
    }

    fn get(
        &mut self,
        store: &Mutex<Store>,
        peer: &str,
        workspace: String,
        uid: poimen_protocol::v2::Uuid,
    ) -> Reply {
        let guard = lock(store);
        let Ok(resource) = guard.resource(uid) else {
            return error("not_found", "not found");
        };
        // A conversation, or a resource outside the workspace, the machine or the granted kinds, looks the same as a
        // missing one: a peer cannot probe for what it may not see.
        let selector = Selector {
            workspace: workspace.clone(),
            kind: Some(resource.kind.clone()),
            ..Default::default()
        };
        if resource.workspace != workspace
            || resource.owner_machine != self.origin
            || resource
                .spec
                .contains_key(poimen_domain::thread::THREAD_MARK)
            || guard.peer_scope(peer, &self.origin, &selector).is_err()
        {
            return error("not_found", "not found");
        }
        Reply::Resource { resource }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_domain::{
        resource::Spec,
        topology::{MachineId, WorkspaceId},
    };
    use poimen_protocol::v2::Uuid;
    use poimen_protocol::watch::Next;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    struct Fixture(PathBuf, Mutex<Store>);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("peer-reads-{}", Uuid::now_v7()));
            fs::create_dir(&path).unwrap();
            let store = Store::open(&path).unwrap();
            Self(path, Mutex::new(store))
        }
        fn make(&self, kind: &str, name: &str) -> Uuid {
            lock(&self.1)
                .create_resource(
                    kind.into(),
                    MachineId::local(),
                    WorkspaceId::new(1),
                    name.into(),
                    Spec::from_iter([("target".into(), json!("x"))]),
                )
                .unwrap()
                .uid
        }
        fn grant(&self, peer: &str, kinds: &[&str]) {
            let kinds: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
            lock(&self.1).grant_peer(peer, "w1", &kinds).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(crate::state_db_path(&self.0).parent().unwrap());
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn select(kind: &str) -> Selector {
        Selector {
            workspace: "w1".into(),
            kind: Some(kind.into()),
            ..Default::default()
        }
    }

    fn list(kind: &str, continuation: Option<String>) -> Operation {
        Operation::ListResources {
            selector: select(kind),
            continuation,
        }
    }

    fn code(reply: &Reply) -> &str {
        match reply {
            Reply::Error { code, .. } => code,
            _ => "ok",
        }
    }

    #[test]
    fn a_peer_reads_only_what_it_was_granted() {
        let f = Fixture::new();
        f.make("Task", "t1");
        f.make("Run", "r1");
        let mut reads = PeerReads::new("local");
        // No grant yet.
        assert_eq!(
            code(&reads.handle(&f.1, B, list("Task", None))),
            "forbidden"
        );
        f.grant(B, &["Task"]);
        match reads.handle(&f.1, B, list("Task", None)) {
            Reply::Resources { page } => assert_eq!(page.items.len(), 1),
            other => panic!("{other:?}"),
        }
        // Another kind, and another peer, are refused.
        assert_eq!(code(&reads.handle(&f.1, B, list("Run", None))), "forbidden");
        assert_eq!(
            code(&reads.handle(&f.1, C, list("Task", None))),
            "forbidden"
        );
    }

    #[test]
    fn a_paged_list_continues_for_the_same_peer_only() {
        let f = Fixture::new();
        for i in 0..101 {
            f.make("Task", &format!("t{i}"));
        }
        f.grant(B, &["Task"]);
        f.grant(C, &["Task"]);
        let mut reads = PeerReads::new("local");
        let Reply::Resources { page } = reads.handle(&f.1, B, list("Task", None)) else {
            panic!()
        };
        assert_eq!(page.items.len(), 100);
        let Next::Continue(token) = page.next else {
            panic!("expected a continuation")
        };
        // C cannot continue B's list.
        assert_eq!(
            code(&reads.handle(&f.1, C, list("Task", Some(token.clone())))),
            "cursor_expired"
        );
        match reads.handle(&f.1, B, list("Task", Some(token))) {
            Reply::Resources { page } => assert_eq!(page.items.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn revoking_or_narrowing_cuts_the_view_at_once() {
        let f = Fixture::new();
        f.make("Task", "t1");
        f.make("Run", "r1");
        f.grant(B, &["Task", "Run"]);
        let mut reads = PeerReads::new("local");
        let Reply::Resources { page } = reads.handle(&f.1, B, list("Run", None)) else {
            panic!()
        };
        let Next::Watch(cursor) = page.next else {
            panic!()
        };
        let watch = |cursor: &str| Operation::Watch {
            selector: select("Run"),
            cursor: cursor.to_owned(),
            watch_id: Uuid::nil(),
            wait_ms: 0,
        };
        assert!(matches!(
            reads.handle(&f.1, B, watch(&cursor)),
            Reply::Watched { frame: None }
        ));
        // Narrowing to Task removes Run, even with a cursor already in hand.
        f.grant(B, &["Task"]);
        assert_eq!(code(&reads.handle(&f.1, B, watch(&cursor))), "forbidden");
        assert_eq!(code(&reads.handle(&f.1, B, list("Run", None))), "forbidden");
        assert!(matches!(
            reads.handle(&f.1, B, list("Task", None)),
            Reply::Resources { .. }
        ));
        // Revoking removes everything.
        lock(&f.1).revoke_peer(B, None).unwrap();
        assert_eq!(
            code(&reads.handle(&f.1, B, list("Task", None))),
            "forbidden"
        );
    }

    #[test]
    fn a_watch_delivers_changes_inside_the_grant() {
        let f = Fixture::new();
        f.grant(B, &["Task"]);
        let mut reads = PeerReads::new("local");
        let Reply::Resources { page } = reads.handle(&f.1, B, list("Task", None)) else {
            panic!()
        };
        let Next::Watch(cursor) = page.next else {
            panic!()
        };
        f.make("Run", "invisible");
        let watch = |cursor: &str| Operation::Watch {
            selector: select("Task"),
            cursor: cursor.to_owned(),
            watch_id: Uuid::nil(),
            wait_ms: 0,
        };
        // The hidden write only moves the cursor (a bookmark): no document, name or kind leaks.
        let Reply::Watched { frame: Some(mark) } = reads.handle(&f.1, B, watch(&cursor)) else {
            panic!("expected a bookmark")
        };
        let text = serde_json::to_string(&mark).unwrap();
        assert!(matches!(mark.change, watch::Change::Bookmark));
        assert!(
            !text.contains("invisible") && !text.contains("Run"),
            "{text}"
        );
        let uid = f.make("Task", "visible");
        match reads.handle(&f.1, B, watch(&mark.cursor)) {
            Reply::Watched { frame: Some(frame) } => {
                assert!(
                    serde_json::to_string(&frame)
                        .unwrap()
                        .contains(&uid.to_string())
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn get_does_not_reveal_what_a_peer_may_not_see() {
        let f = Fixture::new();
        let task = f.make("Task", "t1");
        let run = f.make("Run", "r1");
        f.grant(B, &["Task"]);
        let mut reads = PeerReads::new("local");
        let get = |uid| Operation::GetResource {
            workspace: "w1".into(),
            uid,
        };
        assert!(matches!(
            reads.handle(&f.1, B, get(task)),
            Reply::Resource { .. }
        ));
        let denied = reads.handle(&f.1, B, get(run));
        let missing = reads.handle(&f.1, B, get(Uuid::from_u128(7)));
        assert_eq!(code(&denied), "not_found");
        assert_eq!(code(&missing), "not_found");
        assert_eq!(format!("{denied:?}"), format!("{missing:?}"));
        // Another peer, or another workspace, gets the same answer.
        assert_eq!(code(&reads.handle(&f.1, C, get(task))), "not_found");
        let elsewhere = Operation::GetResource {
            workspace: "w2".into(),
            uid: task,
        };
        assert_eq!(code(&reads.handle(&f.1, B, elsewhere)), "not_found");
    }

    #[test]
    fn a_peer_with_the_whole_workspace_still_sees_no_conversations() {
        let f = Fixture::new();
        let uid = Uuid::now_v7();
        let (me, ws) = (MachineId::local(), WorkspaceId::new(1));
        let make = |f: &Fixture, uid| {
            let mut store = lock(&f.1);
            store
                .create_thread(&me, ws, uid, "", std::path::Path::new("/w"), None, None)
                .unwrap();
            store
                .send_to_thread(&me, uid, Uuid::now_v7(), "hi", Some("fake"), true, u64::MAX)
                .unwrap();
        };
        make(&f, uid);
        f.make("Task", "t1");
        f.grant(B, &[]);
        f.grant(C, &["Thread", "Turn"]);
        let mut reads = PeerReads::new("local");
        for (peer, kinds, seen) in [
            (B, [None, Some("Thread")], [1, 0]),
            (C, [Some("Thread"), Some("Turn")], [0, 0]),
        ] {
            for (kind, seen) in kinds.into_iter().zip(seen) {
                let selector = Selector {
                    workspace: "w1".into(),
                    kind: kind.map(str::to_owned),
                    ..Default::default()
                };
                let list = Operation::ListResources {
                    selector: selector.clone(),
                    continuation: None,
                };
                let Reply::Resources { page } = reads.handle(&f.1, peer, list) else {
                    panic!()
                };
                assert_eq!(page.items.len(), seen);
                let Next::Watch(mut cursor) = page.next else {
                    panic!()
                };
                // Nor in what happens next.
                make(&f, Uuid::now_v7());
                for _ in 0..8 {
                    let watch = Operation::Watch {
                        selector: selector.clone(),
                        cursor: cursor.clone(),
                        watch_id: Uuid::now_v7(),
                        wait_ms: 0,
                    };
                    match reads.handle(&f.1, peer, watch) {
                        Reply::Watched { frame: Some(frame) } => {
                            assert!(matches!(frame.change, watch::Change::Bookmark));
                            cursor = frame.cursor;
                        }
                        Reply::Watched { frame: None } => break,
                        other => panic!("{other:?}"),
                    }
                }
            }
            let get = Operation::GetResource {
                workspace: "w1".into(),
                uid,
            };
            assert_eq!(code(&reads.handle(&f.1, peer, get)), "not_found");
            let read = Operation::ThreadGet { thread: uid };
            assert_eq!(
                code(&reads.handle(&f.1, peer, read)),
                "unsupported_capability"
            );
        }
    }

    #[test]
    fn anything_that_is_not_a_read_is_refused() {
        let f = Fixture::new();
        f.grant(B, &[]);
        let mut reads = PeerReads::new("local");
        let cancel = Operation::Cancel {
            workspace: "w1".into(),
            request_id: Uuid::nil(),
            run_uid: Uuid::nil(),
            expected_version: 1,
        };
        assert_eq!(
            code(&reads.handle(&f.1, B, cancel)),
            "unsupported_capability"
        );
        let pane = Operation::ResolvePane {
            pane: "w1:p1".into(),
        };
        assert_eq!(code(&reads.handle(&f.1, B, pane)), "unsupported_capability");
    }
}
