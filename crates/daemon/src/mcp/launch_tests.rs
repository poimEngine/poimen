use super::*;
use crate::store::assignments::{AssignmentOffer, ClaimAssignment, RemoteAttemptPhase};
use poimen_domain::topology::MachineId;
use poimen_protocol::delegation::{DelegationReply, DelegationRequest, LaunchId, StartPermit};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Duplex(io::PipeReader, io::PipeWriter);

impl io::Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

// Execute a peer action at each frame boundary, including cuts while the caller waits.
struct Wire<F> {
    input: io::Cursor<Vec<u8>>,
    output: Vec<u8>,
    on_frame: F,
}

impl<F> io::Read for Wire<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}

impl<F: FnMut(&[u8])> io::Write for Wire<F> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        (self.on_frame)(&self.output);
        self.output.clear();
        Ok(())
    }
}

fn test_store() -> Mutex<Store> {
    let dir = std::env::temp_dir().join(format!("delegate-{}", Uuid::now_v7()));
    std::fs::create_dir(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    Mutex::new(store)
}

#[test]
fn origin_commits_before_permit_and_retains_lost_reply() {
    let db = test_store();
    let authority = MachineId::parse(A).unwrap();
    for case in [
        "bad_prepare",
        "lost_reply",
        "bad_reply",
        "pipe_cut",
        "success",
    ] {
        let assignment_uid = Uuid::now_v7();
        let attempt_uid = Uuid::now_v7();
        let request_id = Uuid::now_v7();
        lock(&db)
            .offer_assignment(
                "scheduler",
                Uuid::now_v7(),
                &authority,
                AssignmentOffer {
                    uid: assignment_uid,
                    workspace: "w1".into(),
                    name: case.into(),
                    run_uid: Uuid::now_v7(),
                    node_uid: Uuid::now_v7(),
                    target: B.into(),
                    memory_bytes: 1048576,
                    cpu_millis: 1000,
                    input_revision: Some("v1".into()),
                },
            )
            .unwrap();
        let claim = lock(&db)
            .claim_assignment(
                B,
                Uuid::now_v7(),
                &authority,
                ClaimAssignment {
                    uid: assignment_uid,
                    requester_peer: B.into(),
                    expected_version: 1,
                    attempt_uid,
                    claim_ttl_ms: crate::DEFAULT_CLAIM_TTL_MS,
                    now_ms: now_epoch_ms(),
                },
            )
            .unwrap();
        let fence = claim.fence;
        let launch = LaunchId {
            assignment_uid,
            attempt_uid,
            fence,
            request_id,
        };
        let request = DelegationRequest::Launch {
            assignment_uid,
            attempt_uid,
            fence,
            request_id,
            workspace: "w1".into(),
            name: case.into(),
            role: "tester".into(),
            task: "test".into(),
            memory_mib: 1,
            permission_ceiling: "read".into(),
            read_only: true,
        };
        if case == "pipe_cut" {
            // Exercise both halves on one real stream. Drop B's final reply after binding a holder.
            let (to_peer, from_origin) = io::pipe().unwrap();
            let (to_origin, from_peer) = io::pipe().unwrap();
            let origin = Duplex(to_origin, from_origin);
            let mut peer = Duplex(to_peer, from_peer);
            let destination = test_store();
            lock(&destination).set_peer_quota(A, 1, 1).unwrap();
            std::thread::scope(|scope| {
                let b = &destination;
                let expected = &request;
                scope.spawn(move || {
                    assert_eq!(
                        &read_frame::<_, DelegationRequest>(&mut peer).unwrap(),
                        expected
                    );
                    assert!(delegation::prepare_start(b, &mut peer, A, launch, 1048576).is_none());
                    lock(b)
                        .bind_remote_attempt_holder(attempt_uid, "s1")
                        .unwrap();
                });
                let err = launch_remote(
                    &db,
                    &authority,
                    B,
                    claim.resource_version,
                    &request,
                    Ok(origin),
                )
                .unwrap_err();
                assert_eq!(err.code, ErrorCode::AmbiguousRecovery);
            });
            assert_eq!(
                lock(&db).resource(assignment_uid).unwrap().status.phase,
                "committed"
            );
            assert_eq!(
                lock(&destination)
                    .remote_attempt_for_assignment(A, assignment_uid)
                    .unwrap()
                    .unwrap()
                    .phase,
                RemoteAttemptPhase::Running
            );
            continue;
        }
        let mut input = Vec::new();
        let mut ready = launch;
        if case == "bad_prepare" {
            ready.request_id = Uuid::now_v7();
        }
        write_frame(&mut input, &DelegationReply::Prepared { launch: ready }).unwrap();
        if case != "lost_reply" {
            write_frame(
                &mut input,
                &DelegationReply::Launched {
                    assignment_uid,
                    attempt_uid,
                    fence: fence + u64::from(case == "bad_reply"),
                    session_id: "s1".into(),
                    pane_id: None,
                    workspace: "w1".into(),
                },
            )
            .unwrap();
        }
        let mut frames = 0;
        let wire = Wire {
            input: io::Cursor::new(input),
            output: vec![],
            on_frame: |mut data: &[u8]| {
                frames += 1;
                let store = db.try_lock().unwrap();
                let phase = store.resource(assignment_uid).unwrap().status.phase;
                if frames == 1 {
                    assert_eq!(phase, "claimed");
                    assert_eq!(
                        read_frame::<_, DelegationRequest>(&mut data).unwrap(),
                        request
                    );
                    let mut old = serde_json::to_value(&request).unwrap();
                    assert_eq!(old["type"], "prepare_launch");
                    old["type"] = "launch".into();
                    assert!(serde_json::from_value::<DelegationRequest>(old).is_err());
                } else {
                    assert_eq!(phase, "committed");
                    assert!(
                        store
                            .lookup_effect_receipt(B, request_id)
                            .unwrap()
                            .is_some()
                    );
                    assert_eq!(
                        read_frame::<_, StartPermit>(&mut data).unwrap().committed,
                        launch
                    );
                }
            },
        };
        let result = launch_remote(
            &db,
            &authority,
            B,
            claim.resource_version,
            &request,
            Ok(wire),
        );
        let phase = lock(&db).resource(assignment_uid).unwrap().status.phase;
        if case == "bad_prepare" {
            assert!(result.is_err());
            assert_eq!(frames, 1);
            assert_eq!(phase, "closed");
        } else {
            assert_eq!(frames, 2);
            assert_eq!(phase, "committed");
            if case == "success" {
                assert_eq!(result.ok().unwrap()["session"], "s1");
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.code, ErrorCode::AmbiguousRecovery);
                assert!(err.message.contains(&assignment_uid.to_string()));
            }
        }
    }
}

#[test]
fn destination_requires_matching_permit_and_confirmed_stop() {
    let db = test_store();
    for case in ["cut", "wrong_fence", "revoked", "cancel", "success"] {
        lock(&db).set_peer_quota(A, 1, 1).unwrap();
        let assignment_uid = Uuid::now_v7();
        let attempt_uid = Uuid::now_v7();
        let launch = LaunchId {
            assignment_uid,
            attempt_uid,
            fence: 1,
            request_id: Uuid::now_v7(),
        };
        let mut input = Vec::new();
        if case != "cut" {
            let committed = LaunchId {
                fence: if case == "wrong_fence" { 2 } else { 1 },
                ..launch
            };
            write_frame(&mut input, &StartPermit { committed }).unwrap();
        }
        let phase = || {
            db.try_lock()
                .unwrap()
                .remote_attempt_for_assignment(A, assignment_uid)
                .unwrap()
                .unwrap()
                .phase
        };
        let cancel = |confirmed| {
            delegation::confirm_stop(&db, A, assignment_uid, attempt_uid, 1, |sid| {
                assert_eq!(sid, SessionId::new(1));
                confirmed
            })
        };
        let mut wire = Wire {
            input: io::Cursor::new(input),
            output: vec![],
            on_frame: |mut data: &[u8]| {
                assert_eq!(
                    read_frame::<_, DelegationReply>(&mut data).unwrap(),
                    DelegationReply::Prepared { launch }
                );
                assert_eq!(phase(), RemoteAttemptPhase::Claiming);
                if case == "revoked" {
                    lock(&db).set_peer_quota(A, 0, 0).unwrap();
                }
                if case == "cancel" {
                    assert!(matches!(
                        cancel(false),
                        DelegationReply::Cancelled { stopped: true, .. }
                    ));
                }
            },
        };
        let refused = delegation::prepare_start(&db, &mut wire, A, launch, 1048576);
        if case == "success" {
            assert!(refused.is_none());
            assert_eq!(phase(), RemoteAttemptPhase::SpawnIntended);
            assert!(matches!(cancel(false), DelegationReply::Refused { .. }));
            lock(&db)
                .bind_remote_attempt_holder(attempt_uid, "s1")
                .unwrap();
            assert!(matches!(cancel(false), DelegationReply::Refused { .. }));
            assert_eq!(phase(), RemoteAttemptPhase::Running);
            assert!(matches!(
                cancel(true),
                DelegationReply::Cancelled { stopped: true, .. }
            ));
            assert_eq!(phase(), RemoteAttemptPhase::Finished);
        } else {
            assert!(refused.is_some(), "{case}");
            assert_eq!(phase(), RemoteAttemptPhase::FailedBeforeStart);
        }
        assert_eq!(
            lock(&db)
                .remote_reservation(attempt_uid)
                .unwrap()
                .unwrap()
                .phase,
            "released"
        );
    }
}

#[test]
fn legacy_peer_rejects_context_before_commit_without_plain_retry() {
    use poimen_protocol::v2::context::Scope as Grant;
    let store = test_store();
    let authority = MachineId::parse(A).unwrap();
    let grant = Grant {
        version: 1,
        assignment: Uuid::now_v7(),
        attempt: Uuid::now_v7(),
        origin: A.into(),
        machine: B.into(),
        workspace: "w1".into(),
        thread: Uuid::now_v7(),
        turn: Uuid::now_v7(),
        revision: 4,
        provider: "claude".into(),
        role: "tester".into(),
        expires_ms: now_epoch_ms() + 10000,
        manifest_sha256: "c".repeat(64),
    };
    let mut frames = 0;
    let mut reply = vec![];
    write_frame(
        &mut reply,
        &DelegationReply::Refused {
            code: "malformed".into(),
            message: "invalid delegation frame".into(),
        },
    )
    .unwrap();
    let wire = Wire {
        input: io::Cursor::new(reply),
        output: vec![],
        on_frame: |mut data: &[u8]| {
            frames += 1;
            let frame = read_frame::<_, Value>(&mut data).unwrap();
            assert_eq!(frame["type"], "context_launch");
            assert!(frame.get("task").is_none());
        },
    };
    let request = DelegationRequest::ContextLaunch {
        scope: Box::new(grant),
        fence: 1,
        request_id: Uuid::now_v7(),
        name: "test".into(),
        permission_ceiling: "deny".into(),
    };
    let error = launch_remote(&store, &authority, B, 2, &request, Ok(wire)).unwrap_err();
    assert!(error.message.starts_with("malformed:"));
    assert_eq!(frames, 1);
}
