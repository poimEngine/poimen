use super::*;
use crate::store::{assignments::*, results::AcceptRemoteResult};
use poimen_domain::topology::MachineId;
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("context-{}", Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(crate::state_db_path(&self.0).parent().unwrap());
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn source(db: &mut Store) -> (Uuid, Selection) {
    let id = Uuid::now_v7();
    let turn = Uuid::now_v7();
    let me = MachineId::local();
    db.create_thread(
        &me,
        "w1".parse().unwrap(),
        id,
        "private title",
        std::path::Path::new("/work"),
        None,
        None,
    )
    .unwrap();
    db.send_to_thread(&me, id, turn, "selected text", Some("fake"), true, 1 << 24)
        .unwrap();
    db.interrupt_thread(&me, id, vec![]).unwrap();
    (
        id,
        Selection {
            turn,
            objective: "test".into(),
            machine: "b".repeat(64),
            provider: "claude".into(),
            role: "tester".into(),
            ttl_ms: 60000,
            decisions: vec![],
            messages: vec![3],
            files: vec![],
            attachments: vec![],
            terminal_excerpt: None,
            deferred: vec![],
        },
    )
}
fn pin(db: &mut Store, thread: Uuid, mut s: Selection, file: Option<Vec<u8>>) -> Outcome<Context> {
    let mut files = BTreeMap::new();
    if let Some(bytes) = file {
        s.files.push("code".into());
        files.insert("code".into(), bytes);
    }
    let m = Manifest {
        commit: None,
        worktree: None,
        dirty: vec![],
        entries: vec![],
        deferred: vec![],
    };
    db.pin_context(&"a".repeat(64), &db.thread(thread).unwrap(), s, m, files)
}
fn authorize(db: &mut Store, c: &Context) {
    let s = &c.scope;
    let authority = MachineId::parse(&s.origin).unwrap();
    db.approve_context(s, c.confirm.as_ref().unwrap()).unwrap();
    db.offer_assignment(
        "operator",
        Uuid::now_v7(),
        &authority,
        AssignmentOffer {
            uid: s.assignment,
            workspace: s.workspace.clone(),
            name: "tester".into(),
            run_uid: Uuid::now_v7(),
            node_uid: Uuid::now_v7(),
            target: s.machine.clone(),
            memory_bytes: 1 << 20,
            cpu_millis: 1000,
            input_revision: Some(s.manifest_sha256.clone()),
        },
    )
    .unwrap();
    let claim = db
        .claim_assignment(
            &s.machine,
            Uuid::now_v7(),
            &authority,
            ClaimAssignment {
                uid: s.assignment,
                requester_peer: s.machine.clone(),
                expected_version: 1,
                attempt_uid: s.attempt,
                claim_ttl_ms: 30000,
                now_ms: now_ms() as i64,
            },
        )
        .unwrap();
    db.commit_assignment_start(
        &s.machine,
        Uuid::now_v7(),
        &authority,
        CommitStart {
            uid: s.assignment,
            requester_peer: s.machine.clone(),
            expected_version: claim.resource_version,
            attempt_uid: s.attempt,
            fence: claim.fence,
            now_ms: now_ms() as i64,
        },
    )
    .unwrap();
}

#[test]
fn explicit_preview_and_scope_guard_every_read() {
    let root = Fixture::new();
    let mut db = root.open();
    let (t, selection) = source(&mut db);
    let mut bad = selection.clone();
    bad.messages = vec![1];
    assert_eq!(pin(&mut db, t, bad, None), Err("missing_reference"));
    let mut bad = selection.clone();
    bad.terminal_excerpt = Some("Bearer never-publish".into());
    assert_eq!(pin(&mut db, t, bad, None), Err("sensitive_context"));
    let mut bad = selection.clone();
    bad.decisions = vec!["x".into(); MAX_ITEMS];
    assert_eq!(pin(&mut db, t, bad, None), Err("invalid_request"));
    let c = pin(&mut db, t, selection, None).unwrap();
    let s = &c.scope;
    assert_eq!(c.manifest.entries.len(), 2);
    let read = |db: &Store, peer: &str, s: &Scope| db.context_block(peer, s, "messages/3", 0);
    assert!(read(&db, &s.machine, s).is_err());
    db.grant_peer(&s.machine, "w1", &["Run".into()]).unwrap();
    assert!(read(&db, &s.machine, s).is_err());
    db.set_peer_quota(&s.machine, 512, 1).unwrap();
    assert!(read(&db, &s.machine, s).is_err());
    assert!(db.approve_context(s, "different").is_err());
    authorize(&mut db, &c);
    db.send_to_thread(
        &MachineId::local(),
        t,
        Uuid::now_v7(),
        "unrelated",
        None,
        true,
        1 << 24,
    )
    .unwrap();
    assert_eq!(
        read(&db, &s.machine, s).unwrap().bytes().unwrap(),
        b"selected text"
    );
    assert!(db.context_block(&s.machine, s, "messages/8", 0).is_err());
    assert!(read(&db, &"c".repeat(64), s).is_err());
    for changed in [
        Scope {
            attempt: Uuid::now_v7(),
            ..s.clone()
        },
        Scope {
            assignment: Uuid::now_v7(),
            ..s.clone()
        },
        Scope {
            provider: "other".into(),
            ..s.clone()
        },
        Scope {
            workspace: "w2".into(),
            ..s.clone()
        },
        Scope {
            thread: Uuid::now_v7(),
            ..s.clone()
        },
        Scope {
            revision: s.revision + 1,
            ..s.clone()
        },
        Scope {
            machine: "c".repeat(64),
            ..s.clone()
        },
        Scope {
            expires_ms: s.expires_ms + 1,
            ..s.clone()
        },
    ] {
        assert!(read(&db, &changed.machine, &changed).is_err());
    }
    assert_eq!(db.context(s.attempt).unwrap().transferred_bytes, 13);
    db.clean_context(&root.0, s.expires_ms).unwrap();
    assert!(read(&db, &s.machine, s).is_err());
    assert!(db.approve_context(s, c.confirm.as_ref().unwrap()).is_err());
}

#[test]
fn interrupted_chunks_warm_hits_deferred_access_revocation_and_offline_expiry() {
    let origin = Fixture::new();
    let worker = Fixture::new();
    let mut a = origin.open();
    let mut b = worker.open();
    let (t, sel) = source(&mut a);
    let data = vec![b'a'; ARTIFACT_CHUNK_BYTES + 5];
    let cold = pin(&mut a, t, sel.clone(), Some(data.clone())).unwrap();
    authorize(&mut a, &cold);
    let s = &cold.scope;
    b.reserve_context(s, &cold.manifest).unwrap();
    let e = cold.manifest.entries.last().unwrap();
    let block = a.context_block(&s.machine, s, &e.path, 0).unwrap();
    b.receive_context(s, e, block.clone()).unwrap();
    drop(b);
    let mut b = worker.open();
    assert!(b.receive_context(s, e, block).is_err());
    let offset = b.context_offset(s, e).unwrap();
    assert_eq!(offset, ARTIFACT_CHUNK_BYTES as u64);
    assert!(b.cached_input(s, &cold.manifest, e).unwrap().is_none());
    let block = a.context_block(&s.machine, s, &e.path, offset).unwrap();
    b.receive_context(s, e, block).unwrap();
    assert_eq!(b.cached_input(s, &cold.manifest, e).unwrap().unwrap(), data);
    assert_eq!(
        a.context(s.attempt).unwrap().transferred_bytes,
        data.len() as u64
    );
    let mut later = sel.clone();
    later.deferred.push(e.path.clone());
    let warm = pin(&mut a, t, later, Some(data.clone())).unwrap();
    authorize(&mut a, &warm);
    let w = &warm.scope;
    b.reserve_context(w, &warm.manifest).unwrap();
    assert!(b.cached_input(w, &warm.manifest, e).is_err());
    assert!(a.check_context(&w.machine, w, Some(&e.path)).is_err());
    assert!(a.context_block(&w.machine, w, &e.path, 0).is_err());
    a.enable_context(w, &e.path).unwrap();
    a.check_context(&w.machine, w, Some(&e.path)).unwrap();
    b.allow_deferred(w, &e.path).unwrap();
    assert_eq!(b.cached_input(w, &warm.manifest, e).unwrap().unwrap(), data);
    assert_eq!(a.context(w.attempt).unwrap().transferred_bytes, 0);
    let changed = Scope {
        provider: "other".into(),
        ..w.clone()
    };
    assert!(b.cached_input(&changed, &warm.manifest, e).is_err());
    let dir = Store::context_dir(&worker.0, s.attempt);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("partial"), b"x").unwrap();
    a.revoke_context(s).unwrap();
    assert!(a.context_block(&s.machine, s, &e.path, offset).is_err());
    b.invalidate_context(&s.origin, s).unwrap();
    drop(b);
    let mut b = worker.open();
    b.clean_context(&worker.0, now_ms() as i64).unwrap();
    assert!(!dir.exists());
    assert!(b.reserve_context(s, &cold.manifest).is_err());
    assert!(b.cached_input(s, &cold.manifest, e).is_err());
    assert!(b.cached_input(w, &warm.manifest, e).unwrap().is_some());
    b.clean_context(&worker.0, w.expires_ms).unwrap();
    assert!(b.cached_input(w, &warm.manifest, e).is_err());
    assert_eq!(
        b.conn
            .query_row("SELECT count(*) FROM context_blobs", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn corrupt_block_scope_quota_and_legacy_version_fail_closed() {
    let f = Fixture::new();
    let mut db = f.open();
    let (t, sel) = source(&mut db);
    let c = pin(&mut db, t, sel, Some(vec![b'x'; MAX_ATTACHMENT_BYTES])).unwrap();
    let s = &c.scope;
    db.reserve_context(s, &c.manifest).unwrap();
    let e = &c.manifest.entries[0];
    assert_eq!(
        db.receive_context(s, e, chunk(s.attempt, &e.path, 0, b"oops").unwrap()),
        Err("checksum_mismatch")
    );
    let old = Scope {
        version: 0,
        ..s.clone()
    };
    let wire = poimen_protocol::delegation::DelegationRequest::ContextLaunch {
        scope: Box::new(old),
        fence: 1,
        request_id: Uuid::now_v7(),
        name: "x".into(),
        permission_ceiling: "deny".into(),
    };
    assert_eq!(wire.check(), Err("context_incompatible"));
    let mut altered = c.manifest.clone();
    altered.entries.pop();
    assert!(db.reserve_context(s, &altered).is_err());
    for _ in 1..15 {
        db.reserve_context(
            &Scope {
                attempt: Uuid::now_v7(),
                ..s.clone()
            },
            &c.manifest,
        )
        .unwrap();
    }
    assert_eq!(
        db.reserve_context(
            &Scope {
                attempt: Uuid::now_v7(),
                ..s.clone()
            },
            &c.manifest
        ),
        Err("quota_exceeded")
    );
}

fn accept(db: &mut Store, s: &Scope, result_uid: Uuid) {
    let payload = b"private-output".to_vec();
    db.accept_remote_result(
        "test",
        Uuid::now_v7(),
        &MachineId::parse(&s.origin).unwrap(),
        AcceptRemoteResult {
            result_uid,
            assignment_uid: s.assignment,
            source_peer: s.machine.clone(),
            attempt_uid: s.attempt,
            fence: 1,
            artifact_ref: "sensitive-path".into(),
            expected_sha256: sha256_hex(&payload),
            payload,
            wait_id: None,
            now_ms: now_ms() as i64,
        },
    )
    .unwrap();
}
#[test]
fn out_of_order_receipts_survive_ack_loss_restart_and_deletion() {
    let root = Fixture::new();
    let mut db = root.open();
    let (t, mut sel) = source(&mut db);
    let one = pin(&mut db, t, sel.clone(), None).unwrap();
    sel.machine = "c".repeat(64);
    let two = pin(&mut db, t, sel.clone(), None).unwrap();
    authorize(&mut db, &one);
    authorize(&mut db, &two);
    let result = Uuid::now_v7();
    accept(&mut db, &two.scope, result);
    drop(db);
    let mut db = root.open();
    let now = now_ms() as i64;
    assert_eq!(
        db.next_context_poll(Poll::Result, now).unwrap().unwrap(),
        one.scope
    );
    assert_eq!(
        db.next_context_poll(Poll::Result, now).unwrap().unwrap(),
        two.scope
    );
    let me = MachineId::local();
    assert!(
        db.context_notice(
            &MachineId::parse("other").unwrap(),
            &two.scope,
            Some(&two.manifest),
            1 << 24
        )
        .is_err()
    );
    assert!(
        db.context_notice(&me, &two.scope, Some(&two.manifest), 1 << 24)
            .unwrap()
    );
    accept(&mut db, &two.scope, result);
    assert!(
        !db.context_notice(&me, &two.scope, Some(&two.manifest), 1 << 24)
            .unwrap()
    );
    accept(&mut db, &one.scope, Uuid::now_v7());
    assert!(
        db.context_notice(&me, &one.scope, Some(&one.manifest), 1 << 24)
            .unwrap()
    );
    let events = serde_json::to_string(&db.thread_events(t, 0).unwrap()).unwrap();
    assert_eq!(events.matches("Remote result").count(), 2);
    assert!(events.contains("review required") && events.contains("base unchanged"));
    assert!(!events.contains("private-output") && !events.contains("sensitive-path"));
    let late = pin(&mut db, t, sel, None).unwrap();
    authorize(&mut db, &late);
    db.delete_thread(&me, t).unwrap();
    accept(&mut db, &late.scope, Uuid::now_v7());
    assert!(db.context_notice(&me, &late.scope, None, 1 << 24).is_err());
    assert!(db.context(late.scope.attempt).is_err());
}

#[test]
fn sqlite_disk_full_rolls_back_the_block_and_confirmation_offset() {
    let fixture = Fixture::new();
    let mut db = fixture.open();
    let (t, sel) = source(&mut db);
    let bytes = vec![b'z'; MAX_ATTACHMENT_BYTES];
    let c = pin(&mut db, t, sel, Some(bytes.clone())).unwrap();
    let s = &c.scope;
    db.reserve_context(s, &c.manifest).unwrap();
    let e = c.manifest.entries.last().unwrap();
    let pages: u64 = db
        .conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    db.conn
        .execute_batch(&format!("PRAGMA max_page_count={pages};"))
        .unwrap();
    let first = chunk(s.attempt, &e.path, 0, &bytes).unwrap();
    assert_eq!(
        db.receive_context(s, e, first.clone()),
        Err("storage_error")
    );
    assert_eq!(db.context_offset(s, e).unwrap(), 0);
    assert!(db.cached_input(s, &c.manifest, e).unwrap().is_none());
    db.conn
        .execute_batch("PRAGMA max_page_count=1073741823;")
        .unwrap();
    db.receive_context(s, e, first).unwrap();
    assert_eq!(
        db.context_offset(s, e).unwrap(),
        ARTIFACT_CHUNK_BYTES as u64
    );
}

#[test]
fn attachment_must_be_complete_linked_and_scoped_to_the_thread() {
    use crate::store::attachments::{AttachmentLimits, AttachmentUpload};
    use poimen_domain::access::ActorId;
    use sha2::{Digest, Sha256};
    let root = Fixture::new();
    let mut db = root.open();
    let (t, mut sel) = source(&mut db);
    let actor = ActorId::parse("client:1").unwrap();
    let data = b"attachment";
    let upload = AttachmentUpload {
        uid: Uuid::now_v7(),
        message_uid: Uuid::now_v7(),
        size: data.len() as u64,
        sha256: Sha256::digest(data).into(),
    };
    db.begin_attachment(
        &actor,
        &upload,
        &AttachmentLimits {
            file: 64,
            message: 64,
            user: 64,
        },
    )
    .unwrap();
    sel.attachments.push(upload.uid);
    assert_eq!(pin(&mut db, t, sel.clone(), None), Err("missing_reference"));
    db.append_attachment(&actor, upload.uid, 0, data).unwrap();
    assert_eq!(pin(&mut db, t, sel.clone(), None), Err("missing_reference"));
    db.send_with_files(
        &MachineId::local(),
        t,
        upload.message_uid,
        "see attached",
        None,
        true,
        1 << 24,
        Some((&actor, &[upload.uid])),
        None,
        None,
    )
    .unwrap();
    let c = pin(&mut db, t, sel, None).unwrap();
    authorize(&mut db, &c);
    let e = c.manifest.entries.last().unwrap();
    assert_eq!(e.path, format!("attachments/{}", upload.uid));
    assert_eq!(
        db.context_block(&c.scope.machine, &c.scope, &e.path, 0)
            .unwrap()
            .bytes()
            .unwrap(),
        data
    );
    let (other, mut sel) = source(&mut db);
    sel.attachments.push(upload.uid);
    assert_eq!(pin(&mut db, other, sel, None), Err("missing_reference"));
}

#[test]
fn unreachable_peer_does_not_starve_other_results_or_lease_checks() {
    let root = Fixture::new();
    let mut db = root.open();
    let (t, mut sel) = source(&mut db);
    let offline = pin(&mut db, t, sel.clone(), None).unwrap();
    let same_peer = pin(&mut db, t, sel.clone(), None).unwrap();
    sel.machine = "c".repeat(64);
    let healthy = pin(&mut db, t, sel, None).unwrap();
    for c in [&offline, &same_peer, &healthy] {
        authorize(&mut db, c);
    }
    let now = now_ms() as i64;
    let s = db.next_context_poll(Poll::Result, now).unwrap().unwrap();
    assert_eq!(s, offline.scope);
    // Simulate an outstanding call. Other tasks on that peer wait their turn.
    assert_eq!(
        db.next_context_poll(Poll::Result, now).unwrap().unwrap(),
        healthy.scope
    );
    assert_eq!(db.next_context_poll(Poll::Result, now).unwrap(), None);
    let incoming = Scope {
        origin: s.machine.clone(),
        machine: s.origin.clone(),
        ..s.clone()
    };
    db.reserve_context(&incoming, &offline.manifest).unwrap();
    assert_eq!(
        db.next_context_poll(Poll::Lease, now).unwrap().unwrap(),
        incoming
    );
    db.finish_context_poll(Poll::Result, &s, false, now)
        .unwrap();
    db.finish_context_poll(Poll::Result, &healthy.scope, true, now)
        .unwrap();
    assert_eq!(
        db.next_context_poll(Poll::Result, now + 2999).unwrap(),
        None
    );
    assert_eq!(
        db.next_context_poll(Poll::Result, now + 3000)
            .unwrap()
            .unwrap(),
        same_peer.scope
    );
    assert_eq!(
        db.next_context_poll(Poll::Result, now + 3000)
            .unwrap()
            .unwrap(),
        healthy.scope
    );
    drop(db);
    let db = root.open();
    assert_eq!(
        db.next_context_poll(Poll::Lease, now + 3000)
            .unwrap()
            .unwrap(),
        incoming
    );
}
