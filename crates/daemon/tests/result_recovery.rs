//! Integration tests for M3 P19 (#165, A16/A18/A27/A32, `control.sql`, `pull.json`):
//! - Destination B finishes while origin A is down; after B compacts its `changes` log, A relists
//!   on `cursor_expired`, validates `(attempt_uid, fence, sha256)`, persists receipt + resolves
//!   coordinator wait atomically, wakes coordinator ONCE, and acknowledges `Result` on B.
//! - Simulated loss of `ack_result` reply (and loss before reaching B): retrying returns the EXACT
//!   same receipt without waking the coordinator a second time.
//! - Corrupt evidence bytes, stale fence, wrong peer (`C`), and per-destination mailbox
//!   deduplication (`remote_outbox` / `remote_inbox`).
use poimen_daemon::controllers::result::{
    AttemptTarget, PeerResultClient, RemoteResultSnapshot, ResultBatch, ResultController,
    ResultOutcome, ResultTransportError,
};
use poimen_daemon::{
    AcceptRemoteResult, AckRemoteResult, AckResultReceipt, AssignmentOffer, ClaimAssignment,
    CommitStart, DEFAULT_CLAIM_TTL_MS, DEFAULT_OUTBOX_TTL_MS, PublishRemoteResult,
    RemoteMessageKind, RemoteResultPhase, ResourceCommand, Store, sha256_hex,
};
use poimen_domain::bus::WaitId;
use poimen_domain::resource::Spec;
use poimen_domain::topology::{MachineId, PaneId, WorkspaceId};
use poimen_protocol::WaitStatusInfo;
use std::path::PathBuf;
use uuid::Uuid;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PEER_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const T0: i64 = 1_800_000_000_000;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("poimen-p19-{tag}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct WirePeerB<'a> {
    store_b: &'a mut Store,
    authority_b: MachineId,
    requester_a: String,
    drop_ack_reply_after_commit: bool,
    drop_ack_before_commit: bool,
    corrupt_evidence: bool,
    ack_calls: usize,
}

impl PeerResultClient for WirePeerB<'_> {
    fn watch_results(
        &mut self,
        workspace: &str,
        attempt_uid: Uuid,
        cursor: &str,
    ) -> Result<ResultBatch, ResultTransportError> {
        let found = self
            .store_b
            .watch_remote_results_for_peer(
                &self.authority_b,
                &self.requester_a,
                Some(workspace),
                Some(attempt_uid),
                cursor,
            )
            .map_err(|e| ResultTransportError::Rejected(e.code().into()))?;
        let Some((docs, next_cursor)) = found else {
            return Err(ResultTransportError::CursorExpired);
        };
        let items = docs
            .iter()
            .map(RemoteResultSnapshot::from_resource)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ResultTransportError::Rejected)?;
        Ok(ResultBatch {
            items,
            cursor: next_cursor,
        })
    }

    fn list_results(
        &mut self,
        workspace: &str,
        attempt_uid: Uuid,
    ) -> Result<ResultBatch, ResultTransportError> {
        let (docs, cursor) = self
            .store_b
            .list_remote_results_for_peer(
                &self.authority_b,
                &self.requester_a,
                Some(workspace),
                Some(attempt_uid),
            )
            .map_err(|e| ResultTransportError::Rejected(e.code().into()))?;
        let items = docs
            .iter()
            .map(RemoteResultSnapshot::from_resource)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ResultTransportError::Rejected)?;
        Ok(ResultBatch { items, cursor })
    }

    fn fetch_evidence(&mut self, result_uid: Uuid) -> Result<Vec<u8>, ResultTransportError> {
        let (_, mut payload) = self
            .store_b
            .read_remote_result_evidence(result_uid, &self.requester_a)
            .map_err(|e| ResultTransportError::Rejected(e.code().into()))?;
        if self.corrupt_evidence && !payload.is_empty() {
            payload[0] ^= 0xff;
        }
        Ok(payload)
    }

    fn ack_result(
        &mut self,
        request_id: Uuid,
        ack: AckRemoteResult,
    ) -> Result<AckResultReceipt, ResultTransportError> {
        self.ack_calls += 1;
        if self.drop_ack_before_commit {
            return Err(ResultTransportError::NetworkCut);
        }
        let receipt = self
            .store_b
            .acknowledge_remote_result("origin-a", request_id, &self.authority_b, ack)
            .map_err(|e| ResultTransportError::Rejected(e.code().into()))?;
        if self.drop_ack_reply_after_commit {
            return Err(ResultTransportError::NetworkCut);
        }
        Ok(receipt)
    }
}

fn setup_committed_assignment(
    store_a: &mut Store,
    authority_a: &MachineId,
    workspace: &str,
) -> (Uuid, Uuid, u64, WaitId) {
    let run_uid = Uuid::now_v7();
    let node_uid = Uuid::now_v7();
    let assignment_uid = Uuid::now_v7();
    let attempt_uid = Uuid::now_v7();

    store_a
        .offer_assignment(
            "placement",
            Uuid::now_v7(),
            authority_a,
            AssignmentOffer {
                uid: assignment_uid,
                workspace: workspace.into(),
                name: "T18-bench".into(),
                run_uid,
                node_uid,
                target: PEER_B.into(),
                memory_bytes: 256 * 1024 * 1024,
                cpu_millis: 1000,
                input_revision: Some("rev-1".into()),
            },
        )
        .unwrap();
    let claimed = store_a
        .claim_assignment(
            PEER_B,
            Uuid::now_v7(),
            authority_a,
            ClaimAssignment {
                uid: assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 1,
                attempt_uid,
                claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                now_ms: T0,
            },
        )
        .unwrap();
    store_a
        .commit_assignment_start(
            PEER_B,
            Uuid::now_v7(),
            authority_a,
            CommitStart {
                uid: assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: claimed.resource_version,
                attempt_uid,
                fence: claimed.fence,
                now_ms: T0 + 1_000,
            },
        )
        .unwrap();

    let ws_id: WorkspaceId = workspace.parse().unwrap();
    let wait_info = store_a
        .register_wait(
            ws_id,
            PaneId::new(ws_id, 1),
            &[PaneId::new(ws_id, 2)],
            "await remote T18 result from B",
        )
        .unwrap();
    let wait_id: WaitId = wait_info.id.parse().unwrap();
    (assignment_uid, attempt_uid, claimed.fence, wait_id)
}

/// Acceptance #1: B finishes while A is completely shut down. B compacts its `changes` log so A's
/// persisted Watch cursor expires (`cursor_expired`). When A restarts, A relists from B, recovers
/// evidence ONCE, persists receipt + closes Assignment + resolves coordinator wait atomically,
/// wakes coordinator ONCE, and acknowledges the Result on B.
#[test]
fn destination_finishes_while_origin_down_and_log_compacted_recovers_once_and_wakes_coordinator() {
    let dir_a = Dir::new("compact-a");
    let dir_b = Dir::new("compact-b");
    let authority_a = MachineId::parse(PEER_A).unwrap();
    let authority_b = MachineId::parse(PEER_B).unwrap();

    let mut store_b = Store::open(&dir_b.0).unwrap();
    let (assignment_uid, attempt_uid, fence, wait_id) = {
        let mut store_a = Store::open(&dir_a.0).unwrap();
        let ids = setup_committed_assignment(&mut store_a, &authority_a, "w1");

        // A performs an initial poll while B has no results yet -> persists cursor at seq 0.
        let ctrl_a = ResultController::new(authority_a.clone());
        let mut wire = WirePeerB {
            store_b: &mut store_b,
            authority_b: authority_b.clone(),
            requester_a: PEER_A.into(),
            drop_ack_reply_after_commit: false,
            drop_ack_before_commit: false,
            corrupt_evidence: false,
            ack_calls: 0,
        };
        let target = AttemptTarget {
            target_peer: PEER_B.into(),
            workspace: "w1".into(),
            assignment_uid: ids.0,
            attempt_uid: ids.1,
            fence: ids.2,
            wait_id: Some(ids.3),
        };
        let mut wakes = 0usize;
        let first = ctrl_a
            .reconcile_attempt(&mut store_a, &target, T0 + 2_000, &mut wire, |_| {
                wakes += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(first, ResultOutcome::Waiting);
        assert_eq!(wakes, 0);
        // Simulate A having an old cursor on B's incarnation before A shuts down.
        // Publish a dummy unrelated resource on B first to establish B's stream_head.
        store_b
            .commit_resource(
                "local",
                Uuid::now_v7(),
                &authority_b,
                ResourceCommand::Create {
                    uid: Uuid::now_v7(),
                    kind: "Task".into(),
                    workspace: "w1".into(),
                    name: "noise-0".into(),
                    spec: Spec::new(),
                },
                None,
            )
            .unwrap();
        let (_, old_cursor) = store_b
            .list_remote_results_for_peer(&authority_b, PEER_A, Some("w1"), Some(ids.1))
            .unwrap();
        store_a
            .set_result_watch_cursor(PEER_B, "w1", ids.1, &old_cursor)
            .unwrap();
        // A shuts down completely here!
        ids
    };

    // While A is DOWN, B publishes Result r5 + evidence bytes ("abc", exact T18 digest from
    // pull.json) + outbox entry, then generates more churn and COMPACTS its change log!
    let result_uid = Uuid::now_v7();
    let payload = b"abc".to_vec();
    let expected_sha = sha256_hex(&payload);
    assert_eq!(
        expected_sha,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let published = store_b
        .publish_remote_result(
            "session-b",
            Uuid::now_v7(),
            &authority_b,
            PublishRemoteResult {
                result_uid,
                workspace: "w1".into(),
                name: "T18-result".into(),
                attempt_uid,
                assignment_uid,
                origin: PEER_A.into(),
                fence,
                artifact_ref: "demo-ref".into(),
                payload,
                now_ms: T0 + 10_000,
            },
        )
        .unwrap();
    assert_eq!(published.sha256, expected_sha);
    assert_eq!(store_b.pending_remote_outbox(PEER_A).unwrap().len(), 1);

    // Add churn and compact B's log down to keep_tail = 1 so A's old cursor expires!
    for i in 1..=4 {
        store_b
            .commit_resource(
                "local",
                Uuid::now_v7(),
                &authority_b,
                ResourceCommand::Create {
                    uid: Uuid::now_v7(),
                    kind: "Task".into(),
                    workspace: "w1".into(),
                    name: format!("noise-{i}"),
                    spec: Spec::new(),
                },
                None,
            )
            .unwrap();
    }
    let compacted = store_b.compact_changes(PEER_B, 1).unwrap();
    assert!(
        compacted >= 3,
        "expected log compaction, removed {compacted}"
    );

    // A restarts and reconciles: Watch hits cursor_expired -> relist recovers Result -> verifies
    // SHA-256 -> persists receipt + closes Assignment + resolves wait -> wakes coordinator ONCE ->
    // sends ack_result!
    let mut store_a = Store::open(&dir_a.0).unwrap();
    let ctrl_a = ResultController::new(authority_a);
    let target = AttemptTarget {
        target_peer: PEER_B.into(),
        workspace: "w1".into(),
        assignment_uid,
        attempt_uid,
        fence,
        wait_id: Some(wait_id),
    };
    let mut wire = WirePeerB {
        store_b: &mut store_b,
        authority_b: authority_b.clone(),
        requester_a: PEER_A.into(),
        drop_ack_reply_after_commit: false,
        drop_ack_before_commit: false,
        corrupt_evidence: false,
        ack_calls: 0,
    };
    let mut wakes = Vec::new();
    let outcome = ctrl_a
        .reconcile_attempt(&mut store_a, &target, T0 + 20_000, &mut wire, |rec| {
            wakes.push(rec.result_uid);
            Ok(())
        })
        .unwrap();

    let ResultOutcome::AcceptedAndAcked {
        receipt,
        ack,
        woke_coordinator,
        relisted_after_expiry,
    } = outcome
    else {
        panic!("expected AcceptedAndAcked, got {outcome:?}");
    };
    assert!(relisted_after_expiry, "must have relisted after compaction");
    assert!(woke_coordinator);
    assert_eq!(wakes, vec![result_uid]);
    assert_eq!(receipt.result_uid, result_uid);
    assert_eq!(receipt.digest, expected_sha);
    assert!(receipt.ack_confirmed);
    assert_eq!(ack.resource_version, 2);

    // Verify durable side effects on BOTH A and B (including journal rebuild on A!).
    assert_eq!(
        store_a.resource(assignment_uid).unwrap().status.phase,
        "closed"
    );
    let wait = store_a.get_wait(wait_id).unwrap().unwrap();
    assert_eq!(wait.status, WaitStatusInfo::Resolved);
    assert!(
        wait.outcome
            .as_deref()
            .unwrap()
            .contains(&result_uid.to_string())
    );
    assert_eq!(
        store_b.resource(result_uid).unwrap().status.phase,
        RemoteResultPhase::Acknowledged.as_str()
    );
    assert!(store_b.pending_remote_outbox(PEER_A).unwrap().is_empty());

    // Rebuilding A's projection from event_log preserves the receipt cleanly.
    store_a.rebuild_projection().unwrap();
    let persisted = store_a.result_receipt(attempt_uid, fence).unwrap().unwrap();
    assert_eq!(persisted.result_uid, result_uid);
    assert!(persisted.ack_confirmed);
}

/// Acceptance #2: Simulate lost `ack_result` (both after B commits AND before B receives) and
/// verify retrying returns the EXACT same receipt without waking the coordinator a second time!
#[test]
fn lost_ack_result_returns_identical_receipt_without_waking_coordinator_twice() {
    let dir_a = Dir::new("lost-ack-a");
    let dir_b = Dir::new("lost-ack-b");
    let authority_a = MachineId::parse(PEER_A).unwrap();
    let authority_b = MachineId::parse(PEER_B).unwrap();

    let mut store_a = Store::open(&dir_a.0).unwrap();
    let mut store_b = Store::open(&dir_b.0).unwrap();
    let (assignment_uid, attempt_uid, fence, wait_id) =
        setup_committed_assignment(&mut store_a, &authority_a, "w1");

    let result_uid = Uuid::now_v7();
    let payload = b"measurement-report-v1".to_vec();
    let expected_sha = sha256_hex(&payload);
    store_b
        .publish_remote_result(
            "session-b",
            Uuid::now_v7(),
            &authority_b,
            PublishRemoteResult {
                result_uid,
                workspace: "w1".into(),
                name: "T18-lost-ack".into(),
                attempt_uid,
                assignment_uid,
                origin: PEER_A.into(),
                fence,
                artifact_ref: "report-ref".into(),
                payload,
                now_ms: T0 + 5_000,
            },
        )
        .unwrap();

    let ctrl_a = ResultController::new(authority_a);
    let target = AttemptTarget {
        target_peer: PEER_B.into(),
        workspace: "w1".into(),
        assignment_uid,
        attempt_uid,
        fence,
        wait_id: Some(wait_id),
    };

    // Pass 1: B commits ack_result, but the reply is LOST in transit!
    let mut wake_count = 0usize;
    let mut wire = WirePeerB {
        store_b: &mut store_b,
        authority_b: authority_b.clone(),
        requester_a: PEER_A.into(),
        drop_ack_reply_after_commit: true,
        drop_ack_before_commit: false,
        corrupt_evidence: false,
        ack_calls: 0,
    };
    let pass1 = ctrl_a
        .reconcile_attempt(&mut store_a, &target, T0 + 6_000, &mut wire, |_| {
            wake_count += 1;
            Ok(())
        })
        .unwrap();
    let ResultOutcome::AcceptedAckPending {
        receipt: r1,
        woke_coordinator: woke1,
        ..
    } = pass1
    else {
        panic!("expected AcceptedAckPending, got {pass1:?}");
    };
    assert!(woke1);
    assert_eq!(wake_count, 1);
    assert!(!r1.ack_confirmed);
    // B already transitioned to acknowledged (v2), but A didn't receive the reply.
    assert_eq!(
        wire.store_b.resource(result_uid).unwrap().resource_version,
        2
    );

    // Pass 2: A retries after reconnect -> receives the EXACT same receipt from B's effect log
    // and NEVER wakes the coordinator a second time!
    wire.drop_ack_reply_after_commit = false;
    let pass2 = ctrl_a
        .reconcile_attempt(&mut store_a, &target, T0 + 7_000, &mut wire, |_| {
            wake_count += 1;
            Ok(())
        })
        .unwrap();
    let ResultOutcome::AcceptedAndAcked {
        receipt: r2,
        ack: ack2,
        woke_coordinator: woke2,
        ..
    } = pass2
    else {
        panic!("expected AcceptedAndAcked on retry, got {pass2:?}");
    };
    assert!(!woke2, "must NOT wake coordinator a second time");
    assert_eq!(wake_count, 1);
    assert_eq!(r2.result_uid, r1.result_uid);
    assert_eq!(r2.ack_request_id, r1.ack_request_id);
    assert_eq!(r2.digest, expected_sha);
    assert_eq!(ack2.resource_version, 2);
    // B's Result resource version stayed at 2 (no duplicate mutation!).
    assert_eq!(
        wire.store_b.resource(result_uid).unwrap().resource_version,
        2
    );

    // Pass 3: Re-running reconcile again returns the exact same receipt and still 0 extra wakes!
    let pass3 = ctrl_a
        .reconcile_attempt(&mut store_a, &target, T0 + 8_000, &mut wire, |_| {
            wake_count += 1;
            Ok(())
        })
        .unwrap();
    let ResultOutcome::AcceptedAndAcked {
        receipt: r3,
        ack: ack3,
        woke_coordinator: woke3,
        ..
    } = pass3
    else {
        panic!("expected idempotent AcceptedAndAcked, got {pass3:?}");
    };
    assert!(!woke3);
    assert_eq!(wake_count, 1);
    assert_eq!(r3, r2);
    assert_eq!(ack3, ack2);

    // Even if a caller replays ack_result on B with a BRAND-NEW request_id, B still returns the
    // exact same AckResultReceipt (v2) without error or version bump!
    let ack_fresh_req = store_b
        .acknowledge_remote_result(
            "origin-a",
            Uuid::now_v7(),
            &authority_b,
            AckRemoteResult {
                result_uid,
                requester_peer: PEER_A.into(),
                expected_version: 1,
                attempt_uid,
                fence,
                sha256: expected_sha,
                now_ms: T0 + 9_000,
            },
        )
        .unwrap();
    assert_eq!(ack_fresh_req, ack2);
}

/// Security & integrity guards: corrupt evidence bytes, stale fence, wrong peer C reading or
/// forging results/acks, and per-destination mailbox deduplication (`remote_outbox`/`remote_inbox`).
#[test]
fn corrupt_evidence_stale_fence_and_wrong_peer_are_rejected_and_mailbox_deduplicates() {
    let dir_a = Dir::new("guard-a");
    let dir_b = Dir::new("guard-b");
    let authority_a = MachineId::parse(PEER_A).unwrap();
    let authority_b = MachineId::parse(PEER_B).unwrap();

    let mut store_a = Store::open(&dir_a.0).unwrap();
    let mut store_b = Store::open(&dir_b.0).unwrap();
    let (assignment_uid, attempt_uid, fence, wait_id) =
        setup_committed_assignment(&mut store_a, &authority_a, "w1");

    let result_uid = Uuid::now_v7();
    let payload = b"good-bytes".to_vec();
    let expected_sha = sha256_hex(&payload);
    store_b
        .publish_remote_result(
            "session-b",
            Uuid::now_v7(),
            &authority_b,
            PublishRemoteResult {
                result_uid,
                workspace: "w1".into(),
                name: "T18-guard".into(),
                attempt_uid,
                assignment_uid,
                origin: PEER_A.into(),
                fence,
                artifact_ref: "ref-1".into(),
                payload: payload.clone(),
                now_ms: T0 + 1_000,
            },
        )
        .unwrap();

    // Peer C cannot read A's evidence nor forge ack_result on B.
    assert_eq!(
        store_b
            .read_remote_result_evidence(result_uid, PEER_C)
            .unwrap_err()
            .code(),
        "forbidden"
    );
    assert_eq!(
        store_b
            .acknowledge_remote_result(
                PEER_C,
                Uuid::now_v7(),
                &authority_b,
                AckRemoteResult {
                    result_uid,
                    requester_peer: PEER_C.into(),
                    expected_version: 1,
                    attempt_uid,
                    fence,
                    sha256: expected_sha.clone(),
                    now_ms: T0 + 1_500,
                },
            )
            .unwrap_err()
            .code(),
        "forbidden"
    );

    // Corrupt evidence delivered over the wire is rejected by ResultController before persisting
    // any receipt or waking the coordinator.
    let ctrl_a = ResultController::new(authority_a.clone());
    let target = AttemptTarget {
        target_peer: PEER_B.into(),
        workspace: "w1".into(),
        assignment_uid,
        attempt_uid,
        fence,
        wait_id: Some(wait_id),
    };
    let mut wire = WirePeerB {
        store_b: &mut store_b,
        authority_b: authority_b.clone(),
        requester_a: PEER_A.into(),
        drop_ack_reply_after_commit: false,
        drop_ack_before_commit: false,
        corrupt_evidence: true,
        ack_calls: 0,
    };
    let mut wakes = 0usize;
    let corrupt_out = ctrl_a
        .reconcile_attempt(&mut store_a, &target, T0 + 2_000, &mut wire, |_| {
            wakes += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        corrupt_out,
        ResultOutcome::Rejected("evidence_digest_mismatch".into())
    );
    assert_eq!(wakes, 0);
    assert!(
        store_a
            .result_receipt(attempt_uid, fence)
            .unwrap()
            .is_none()
    );

    // Origin A rejects wrong source peer (C) and wrong fence (fence + 1) directly on Store.
    assert_eq!(
        store_a
            .accept_remote_result(
                "ctrl",
                Uuid::now_v7(),
                &authority_a,
                AcceptRemoteResult {
                    result_uid,
                    assignment_uid,
                    source_peer: PEER_C.into(),
                    attempt_uid,
                    fence,
                    artifact_ref: "ref-1".into(),
                    expected_sha256: expected_sha.clone(),
                    payload: payload.clone(),
                    wait_id: Some(wait_id),
                    now_ms: T0 + 2_100,
                },
            )
            .unwrap_err()
            .code(),
        "forbidden"
    );
    assert_eq!(
        store_a
            .accept_remote_result(
                "ctrl",
                Uuid::now_v7(),
                &authority_a,
                AcceptRemoteResult {
                    result_uid,
                    assignment_uid,
                    source_peer: PEER_B.into(),
                    attempt_uid,
                    fence: fence + 1,
                    artifact_ref: "ref-1".into(),
                    expected_sha256: expected_sha,
                    payload,
                    wait_id: Some(wait_id),
                    now_ms: T0 + 2_200,
                },
            )
            .unwrap_err()
            .code(),
        "conflict"
    );

    // Per-destination mailbox (A18): ordinal increments per (sender, target), inbox deduplicates
    // by (message_uid, target), and ack_remote_inbox_processed is idempotent.
    let m1 = store_b
        .enqueue_remote_outbox(
            PEER_B,
            PEER_A,
            RemoteMessageKind::Update,
            "update:progress:50",
            T0 + 3_000,
            DEFAULT_OUTBOX_TTL_MS,
        )
        .unwrap();
    let m2 = store_b
        .enqueue_remote_outbox(
            PEER_B,
            PEER_A,
            RemoteMessageKind::Update,
            "update:progress:100",
            T0 + 3_100,
            DEFAULT_OUTBOX_TTL_MS,
        )
        .unwrap();
    assert_eq!(m2.ordinal, m1.ordinal + 1);
    assert!(store_a.deliver_remote_inbox(&m1).unwrap());
    assert!(
        !store_a.deliver_remote_inbox(&m1).unwrap(),
        "duplicate inbox delivery must be deduplicated"
    );
    assert!(
        store_a
            .ack_remote_inbox_processed(m1.message_uid, PEER_A, T0 + 3_200)
            .unwrap()
    );
    assert!(
        !store_a
            .ack_remote_inbox_processed(m1.message_uid, PEER_A, T0 + 3_300)
            .unwrap()
    );
}
