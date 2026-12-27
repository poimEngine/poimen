//! Integration tests for M3 P18a (#164, A15/A16/A32): network cuts around `commit_start`,
//! pre-commit and post-commit cancellations (`cancel_pending` + stop ack), stale observation
//! separation (`unknown_stale`), and full origin A shutdown/restart reconciliation from B's
//! durable attempt record without duplicate measurement.
use poimen_daemon::controllers::claim::{
    ClaimController, ClaimOutcome, ClaimTransportError, ObservationFreshness, OriginClaimClient,
    STALE_OBSERVATION_MS,
};
use poimen_daemon::controllers::pull::{ClaimCandidate, LocalCapacity};
use poimen_daemon::{
    AckAssignmentStop, AssignmentOffer, AssignmentPhase, CancelAssignment, ClaimAssignment,
    ClaimReceipt, CommitStart, CommitStartReceipt, DEFAULT_CLAIM_TTL_MS, RemoteAttemptPhase,
    StopAckReceipt, Store,
};
use poimen_domain::topology::MachineId;
use std::path::PathBuf;
use uuid::Uuid;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PEER_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const T0: i64 = 1_800_000_000_000;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("poimen-p18a-{tag}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct WireOrigin<'a> {
    store_a: &'a mut Store,
    authority_a: MachineId,
    requester: String,
    clock_ms: i64,
    drop_commit_reply: bool,
}

impl OriginClaimClient for WireOrigin<'_> {
    fn claim(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
    ) -> Result<ClaimReceipt, ClaimTransportError> {
        self.store_a
            .claim_assignment(
                &self.requester,
                request_id,
                &self.authority_a,
                ClaimAssignment {
                    uid: assignment_uid,
                    requester_peer: self.requester.clone(),
                    expected_version,
                    attempt_uid,
                    claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                    now_ms: self.clock_ms,
                },
            )
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))
    }

    fn commit_start(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<CommitStartReceipt, ClaimTransportError> {
        let r = self
            .store_a
            .commit_assignment_start(
                &self.requester,
                request_id,
                &self.authority_a,
                CommitStart {
                    uid: assignment_uid,
                    requester_peer: self.requester.clone(),
                    expected_version,
                    attempt_uid,
                    fence,
                    now_ms: self.clock_ms,
                },
            )
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))?;
        if self.drop_commit_reply {
            return Err(ClaimTransportError::NetworkCut);
        }
        Ok(r)
    }

    fn lookup_commit_effect(
        &mut self,
        request_id: Uuid,
    ) -> Result<Option<CommitStartReceipt>, ClaimTransportError> {
        let found = self
            .store_a
            .lookup_effect_receipt(&self.requester, request_id)
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))?;
        Ok(found.map(|(_, json)| serde_json::from_str(&json).unwrap()))
    }

    fn assignment_status(
        &mut self,
        assignment_uid: Uuid,
    ) -> Result<(AssignmentPhase, u64), ClaimTransportError> {
        let doc = self
            .store_a
            .resource(assignment_uid)
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))?;
        let phase = AssignmentPhase::parse(&doc.status.phase)
            .ok_or_else(|| ClaimTransportError::Rejected("invalid_phase".into()))?;
        Ok((phase, doc.resource_version))
    }

    fn ack_stop(
        &mut self,
        request_id: Uuid,
        assignment_uid: Uuid,
        expected_version: u64,
        attempt_uid: Uuid,
        fence: u64,
    ) -> Result<StopAckReceipt, ClaimTransportError> {
        self.store_a
            .acknowledge_assignment_stop(
                &self.requester,
                request_id,
                &self.authority_a,
                AckAssignmentStop {
                    uid: assignment_uid,
                    requester_peer: self.requester.clone(),
                    expected_version,
                    attempt_uid,
                    fence,
                    now_ms: self.clock_ms,
                },
            )
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))
    }
}

fn offer_to_b(store_a: &mut Store) -> ClaimCandidate {
    let run_uid = Uuid::now_v7();
    let node_uid = Uuid::now_v7();
    let uid = Uuid::now_v7();
    let memory_bytes = 256 * 1024 * 1024;
    store_a
        .offer_assignment(
            "placement",
            Uuid::now_v7(),
            &MachineId::parse(PEER_A).unwrap(),
            AssignmentOffer {
                uid,
                workspace: "w1".into(),
                name: "T18-measure".into(),
                run_uid,
                node_uid,
                target: PEER_B.into(),
                memory_bytes,
                cpu_millis: 1000,
                input_revision: Some("rev-1".into()),
            },
        )
        .unwrap();
    ClaimCandidate {
        origin: PEER_A.into(),
        assignment_uid: uid,
        run_uid,
        node_uid,
        expected_version: 1,
        generation: 1,
        memory_bytes,
        cpu_millis: 1000,
    }
}

fn cap_ok() -> LocalCapacity {
    LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    }
}

/// Acceptance #1: Losing the `commit_start` reply NEVER enables C (even after a stale timeout).
/// When A requests cancellation in the meantime (`cancel_pending`) and B returns, B recovers the
/// receipt via `lookup_effect`, respects `cancel_pending` (zero spawns!), and acknowledges stop.
#[test]
fn lost_commit_start_reply_never_enables_c_and_b_respects_cancel_pending() {
    let dir_a = Dir::new("c-cancel-a");
    let dir_b = Dir::new("c-cancel-b");
    let mut store_a = Store::open(&dir_a.0).unwrap();
    let store_b = Store::open(&dir_b.0).unwrap();
    store_b.set_peer_quota(PEER_A, 1024, 2).unwrap();

    let authority_a = MachineId::parse(PEER_A).unwrap();
    let candidate = offer_to_b(&mut store_a);
    let ctrl_b = ClaimController::new(PEER_B);
    let mut spawns = 0usize;

    let mut wire = WireOrigin {
        store_a: &mut store_a,
        authority_a: authority_a.clone(),
        requester: PEER_B.into(),
        clock_ms: T0,
        drop_commit_reply: true,
    };
    let cut = ctrl_b
        .reconcile_claim(&store_b, &candidate, cap_ok(), T0, &mut wire, |_, _| {
            spawns += 1;
            Ok("never".into())
        })
        .unwrap();
    let ClaimOutcome::CommitUncertain {
        attempt_uid, fence, ..
    } = cut
    else {
        panic!("expected CommitUncertain, got {cut:?}");
    };
    assert_eq!(spawns, 0);

    // Even when observation becomes unknown_stale (> 75 s), A CANNOT offer the node to C or let C
    // claim the committed assignment!
    assert!(ObservationFreshness::classify(STALE_OBSERVATION_MS).is_stale());
    assert!(!ObservationFreshness::classify(STALE_OBSERVATION_MS - 1).is_stale());

    let c_offer_err = store_a
        .offer_assignment(
            "placement",
            Uuid::now_v7(),
            &authority_a,
            AssignmentOffer {
                uid: Uuid::now_v7(),
                workspace: "w1".into(),
                name: "T18-steal".into(),
                run_uid: candidate.run_uid,
                node_uid: candidate.node_uid,
                target: PEER_C.into(),
                memory_bytes: candidate.memory_bytes,
                cpu_millis: 1000,
                input_revision: Some("rev-1".into()),
            },
        )
        .unwrap_err();
    assert_eq!(c_offer_err.code(), "conflict");

    // Operator requests cancel on A -> transitions committed (v3) -> cancel_pending (v4).
    let cancelled = store_a
        .request_assignment_cancel(
            "operator",
            Uuid::now_v7(),
            &authority_a,
            CancelAssignment {
                uid: candidate.assignment_uid,
                expected_version: 3,
                reason: "operator_cancelled".into(),
                now_ms: T0 + 80_000,
            },
        )
        .unwrap();
    assert_eq!(cancelled.phase, AssignmentPhase::CancelPending);
    assert_eq!(cancelled.resource_version, 4);

    // While cancel_pending, C STILL cannot place on this node nor forge a stop ack, and a stale
    // fence from B is also rejected with conflict.
    let c_ack_err = store_a
        .acknowledge_assignment_stop(
            PEER_C,
            Uuid::now_v7(),
            &authority_a,
            AckAssignmentStop {
                uid: candidate.assignment_uid,
                requester_peer: PEER_C.into(),
                expected_version: 4,
                attempt_uid,
                fence,
                now_ms: T0 + 81_000,
            },
        )
        .unwrap_err();
    assert_eq!(c_ack_err.code(), "forbidden");

    let stale_fence_err = store_a
        .acknowledge_assignment_stop(
            PEER_B,
            Uuid::now_v7(),
            &authority_a,
            AckAssignmentStop {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 4,
                attempt_uid,
                fence: fence + 1,
                now_ms: T0 + 81_500,
            },
        )
        .unwrap_err();
    assert_eq!(stale_fence_err.code(), "conflict");

    // B reconnects: recovers commit receipt via lookup_effect, sees cancel_pending, abstains from
    // spawning, releases reservation, and acknowledges stop so A closes cleanly.
    let mut wire = WireOrigin {
        store_a: &mut store_a,
        authority_a: authority_a.clone(),
        requester: PEER_B.into(),
        clock_ms: T0 + 82_000,
        drop_commit_reply: false,
    };
    let outcome = ctrl_b
        .reconcile_claim(
            &store_b,
            &candidate,
            cap_ok(),
            T0 + 82_000,
            &mut wire,
            |_, _| {
                spawns += 1;
                Ok("must-not-spawn".into())
            },
        )
        .unwrap();
    assert_eq!(
        outcome,
        ClaimOutcome::CancelledAndAcked { attempt_uid, fence }
    );
    assert_eq!(spawns, 0);
    assert_eq!(
        store_a
            .resource(candidate.assignment_uid)
            .unwrap()
            .status
            .phase,
        "closed"
    );
    assert_eq!(
        store_b
            .remote_reservation(attempt_uid)
            .unwrap()
            .unwrap()
            .phase,
        "released"
    );
}

/// Acceptance #2: A cancellation confirmed BEFORE commitment prevents startup (both `claim` and
/// `commit_start` are rejected with `conflict`).
#[test]
fn confirmed_cancel_before_commit_prevents_startup() {
    let dir_a = Dir::new("pre-cancel-a");
    let mut store_a = Store::open(&dir_a.0).unwrap();
    let authority_a = MachineId::parse(PEER_A).unwrap();
    let candidate = offer_to_b(&mut store_a);

    // B claims (v1 -> v2, phase=claimed).
    let attempt_uid = Uuid::now_v7();
    let claimed = store_a
        .claim_assignment(
            PEER_B,
            Uuid::now_v7(),
            &authority_a,
            ClaimAssignment {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 1,
                attempt_uid,
                claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                now_ms: T0,
            },
        )
        .unwrap();
    assert_eq!(claimed.resource_version, 2);

    // Operator cancels BEFORE commit_start -> closes directly (v2 -> v3, phase=closed).
    let cancelled = store_a
        .request_assignment_cancel(
            "operator",
            Uuid::now_v7(),
            &authority_a,
            CancelAssignment {
                uid: candidate.assignment_uid,
                expected_version: 2,
                reason: "cancelled_before_commit".into(),
                now_ms: T0 + 1_000,
            },
        )
        .unwrap();
    assert_eq!(cancelled.phase, AssignmentPhase::Closed);
    assert_eq!(cancelled.resource_version, 3);

    // B tries to commit_start at v2 (stale) or v3 (closed) -> both refused with conflict!
    for ver in [2, 3] {
        let err = store_a
            .commit_assignment_start(
                PEER_B,
                Uuid::now_v7(),
                &authority_a,
                CommitStart {
                    uid: candidate.assignment_uid,
                    requester_peer: PEER_B.into(),
                    expected_version: ver,
                    attempt_uid,
                    fence: claimed.fence,
                    now_ms: T0 + 2_000,
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), "conflict", "version {ver}");
    }
}

/// Acceptance #4: Completely shut down origin A after accepting & committing the assignment: B
/// durably preserves the attempt record (attempt_uid, commit_request_id idempotency key, owner A,
/// holder_uid), and when A restarts (even after `rebuild_projection`) A reconciles from B's record
/// without launching a second measurement. Also verifies post-start `cancel_pending` stop ack.
#[test]
fn full_origin_shutdown_preserves_attempt_on_b_and_reconstructs_a_without_duplicate() {
    let dir_a = Dir::new("shutdown-a");
    let dir_b = Dir::new("shutdown-b");
    let authority_a = MachineId::parse(PEER_A).unwrap();

    let (candidate, attempt_uid, fence, holder_uid) = {
        let mut store_a = Store::open(&dir_a.0).unwrap();
        let store_b = Store::open(&dir_b.0).unwrap();
        store_b.set_peer_quota(PEER_A, 1024, 2).unwrap();

        let candidate = offer_to_b(&mut store_a);
        let ctrl_b = ClaimController::new(PEER_B);
        let mut wire = WireOrigin {
            store_a: &mut store_a,
            authority_a: authority_a.clone(),
            requester: PEER_B.into(),
            clock_ms: T0,
            drop_commit_reply: false,
        };
        let started = ctrl_b
            .reconcile_claim(&store_b, &candidate, cap_ok(), T0, &mut wire, |au, _| {
                Ok(format!("holder-{au}"))
            })
            .unwrap();
        let ClaimOutcome::Started {
            attempt_uid,
            fence,
            holder_uid,
        } = started
        else {
            panic!("expected Started, got {started:?}");
        };
        // Complete shutdown of BOTH stores (dropping connections & writer locks).
        (candidate, attempt_uid, fence, holder_uid)
    };

    // Reopen B independently while A is completely offline: B preserves attempt_uid, idempotency
    // key (`commit_request_id`), owner (`PEER_A`), and live holder_uid.
    let store_b = Store::open(&dir_b.0).unwrap();
    let preserved = store_b.remote_attempts_for_origin(PEER_A).unwrap();
    assert_eq!(preserved.len(), 1);
    let rec_b = &preserved[0];
    assert_eq!(rec_b.attempt_uid, attempt_uid);
    assert_eq!(rec_b.origin, PEER_A);
    assert_eq!(rec_b.assignment_uid, candidate.assignment_uid);
    assert_eq!(rec_b.fence, fence);
    assert_eq!(rec_b.holder_uid.as_deref(), Some(holder_uid.as_str()));
    assert_eq!(rec_b.phase, RemoteAttemptPhase::Running);

    // Reopen A and even rebuild A's projection from its durable journal -> A reconstructs its
    // exact committed assignment & reconciles against B's preserved record without launching twice!
    let mut store_a = Store::open(&dir_a.0).unwrap();
    store_a.rebuild_projection().unwrap();
    let reconciled = store_a
        .reconcile_origin_from_peer_attempt(&authority_a, PEER_B, rec_b)
        .unwrap();
    assert_eq!(reconciled.phase, AssignmentPhase::Committed);
    assert_eq!(reconciled.attempt_uid, Some(attempt_uid));
    assert_eq!(reconciled.fence, Some(fence));

    // A forged fence or wrong peer cannot reconcile against A's locked assignment.
    let mut forged = rec_b.clone();
    forged.fence += 1;
    assert_eq!(
        store_a
            .reconcile_origin_from_peer_attempt(&authority_a, PEER_B, &forged)
            .unwrap_err()
            .code(),
        "conflict"
    );
    assert_eq!(
        store_a
            .reconcile_origin_from_peer_attempt(&authority_a, PEER_C, rec_b)
            .unwrap_err()
            .code(),
        "forbidden"
    );

    // Re-running B's ClaimController against restarted A sees AlreadyRunning and spawns 0 times.
    let ctrl_b = ClaimController::new(PEER_B);
    let mut extra_spawns = 0usize;
    let mut wire = WireOrigin {
        store_a: &mut store_a,
        authority_a: authority_a.clone(),
        requester: PEER_B.into(),
        clock_ms: T0 + 10_000,
        drop_commit_reply: false,
    };
    let again = ctrl_b
        .reconcile_claim(
            &store_b,
            &candidate,
            cap_ok(),
            T0 + 10_000,
            &mut wire,
            |_, _| {
                extra_spawns += 1;
                Ok("duplicate".into())
            },
        )
        .unwrap();
    assert_eq!(
        again,
        ClaimOutcome::AlreadyRunning {
            attempt_uid,
            fence,
            holder_uid: holder_uid.clone(),
        }
    );
    assert_eq!(extra_spawns, 0);

    // Finally, operator cancels the running attempt -> B stops the holder once and acks stop.
    let cancel_req = store_a
        .request_assignment_cancel(
            "operator",
            Uuid::now_v7(),
            &authority_a,
            CancelAssignment {
                uid: candidate.assignment_uid,
                expected_version: 3,
                reason: "stop_running".into(),
                now_ms: T0 + 12_000,
            },
        )
        .unwrap();
    assert_eq!(cancel_req.phase, AssignmentPhase::CancelPending);

    let mut stopped = Vec::new();
    let mut wire = WireOrigin {
        store_a: &mut store_a,
        authority_a,
        requester: PEER_B.into(),
        clock_ms: T0 + 13_000,
        drop_commit_reply: false,
    };
    let acked = ctrl_b
        .handle_cancel_pending(&store_b, PEER_A, candidate.assignment_uid, &mut wire, |h| {
            stopped.push(h.to_owned());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        acked,
        ClaimOutcome::CancelledAndAcked { attempt_uid, fence }
    );
    assert_eq!(stopped, vec![holder_uid]);
    assert_eq!(
        store_a
            .resource(candidate.assignment_uid)
            .unwrap()
            .status
            .phase,
        "closed"
    );
}

#[test]
fn transport_error_cannot_free_a_fenced_node_without_reconciliation() {
    let dir = Dir::new("launch-timeout");
    let mut store = Store::open(&dir.0).unwrap();
    let candidate = offer_to_b(&mut store);
    let uid = candidate.assignment_uid;
    let authority = MachineId::parse(PEER_A).unwrap();
    let mut wire = WireOrigin {
        store_a: &mut store,
        authority_a: authority.clone(),
        requester: PEER_B.into(),
        clock_ms: T0,
        drop_commit_reply: false,
    };
    let attempt = Uuid::now_v7();
    let claim = wire.claim(Uuid::now_v7(), uid, 1, attempt).unwrap();
    let reject_close = |store: &mut Store, version| {
        assert!(
            store
                .finish_assignment(
                    "placement",
                    Uuid::now_v7(),
                    &authority,
                    poimen_daemon::FinishAssignment {
                        uid,
                        expected_version: version,
                        phase: AssignmentPhase::Closed,
                        reason: "transport_error".into(),
                    }
                )
                .is_err()
        );
    };
    reject_close(wire.store_a, claim.resource_version);
    let receipt = wire
        .commit_start(
            Uuid::now_v7(),
            uid,
            claim.resource_version,
            attempt,
            claim.fence,
        )
        .unwrap();
    reject_close(wire.store_a, receipt.resource_version);
    let cancel = store
        .request_assignment_cancel(
            "placement",
            Uuid::now_v7(),
            &authority,
            CancelAssignment {
                uid,
                expected_version: receipt.resource_version,
                reason: "stop".into(),
                now_ms: T0 + 1,
            },
        )
        .unwrap();
    reject_close(&mut store, cancel.resource_version);
    drop(store);
    let mut reopened = Store::open(&dir.0).unwrap();
    assert_eq!(
        reopened.resource(uid).unwrap().status.phase,
        "cancel_pending"
    );
    assert!(
        reopened
            .offer_assignment(
                "placement",
                Uuid::now_v7(),
                &authority,
                AssignmentOffer {
                    uid: Uuid::now_v7(),
                    workspace: "w1".into(),
                    name: "T18-measure".into(),
                    run_uid: candidate.run_uid,
                    node_uid: candidate.node_uid,
                    target: PEER_C.into(),
                    memory_bytes: candidate.memory_bytes,
                    cpu_millis: 1000,
                    input_revision: Some("rev-1".into())
                }
            )
            .is_err()
    );
}
