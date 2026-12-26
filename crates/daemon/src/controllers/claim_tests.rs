use super::*;
use crate::store::assignments::{
    AssignmentOffer, ClaimAssignment, CommitStart, DEFAULT_CLAIM_TTL_MS,
};
use poimen_domain::topology::MachineId;
use std::path::PathBuf;
use uuid::Uuid;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PEER_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const T0: i64 = 1_800_000_000_000;

struct TempStore {
    root: PathBuf,
    store: Store,
}

impl TempStore {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("poimen-claim-{label}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&root).unwrap();
        Self { root, store }
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct MockOrigin<'a> {
    store_a: &'a mut Store,
    authority_a: MachineId,
    requester: String,
    origin_clock_ms: i64,
    drop_commit_reply: bool,
}

impl OriginClaimClient for MockOrigin<'_> {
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
                    now_ms: self.origin_clock_ms,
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
        let receipt = self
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
                    now_ms: self.origin_clock_ms,
                },
            )
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))?;
        if self.drop_commit_reply {
            // Origin durably committed, but the response was lost on the wire!
            return Err(ClaimTransportError::NetworkCut);
        }
        Ok(receipt)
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
                crate::store::assignments::AckAssignmentStop {
                    uid: assignment_uid,
                    requester_peer: self.requester.clone(),
                    expected_version,
                    attempt_uid,
                    fence,
                    now_ms: self.origin_clock_ms,
                },
            )
            .map_err(|e| ClaimTransportError::Rejected(e.code().into()))
    }
}

fn setup_offer(store_a: &mut Store) -> ClaimCandidate {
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

/// Acceptance #1: Cut the network AFTER origin A authorizes/commits `commit_start` and BEFORE the
/// reply reaches B. On reconnect, B resolves via `lookup_effect` and runs EXACTLY ONE process for
/// the authorized attempt; repeated reconciliations never spawn a second process and A locks out
/// any competing claim.
#[test]
fn network_cut_after_commit_before_reply_recovers_with_single_process() {
    let mut a = TempStore::new("cut-a");
    let b = TempStore::new("cut-b");
    b.store.set_peer_quota(PEER_A, 1024, 2).unwrap();

    let candidate = setup_offer(&mut a.store);
    let ctrl = ClaimController::new(PEER_B);
    let cap_ok = LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };

    let mut spawns = Vec::<(Uuid, u64)>::new();

    // 1. Cut right after A commits `commit_start` and before the reply reaches B.
    let mut origin = MockOrigin {
        store_a: &mut a.store,
        authority_a: MachineId::parse(PEER_A).unwrap(),
        requester: PEER_B.into(),
        origin_clock_ms: T0,
        drop_commit_reply: true,
    };
    let cut = ctrl
        .reconcile_claim(&b.store, &candidate, cap_ok, T0, &mut origin, |au, f| {
            spawns.push((au, f));
            Ok(format!("holder-{au}"))
        })
        .unwrap();
    let (attempt_uid, fence) = match cut {
        ClaimOutcome::CommitUncertain {
            attempt_uid, fence, ..
        } => (attempt_uid, fence),
        other => panic!("expected CommitUncertain, got {other:?}"),
    };
    assert_eq!(fence, 1);
    assert!(
        spawns.is_empty(),
        "must NOT spawn while commit reply is lost"
    );

    // Origin A already persisted phase = committed (v3) and locks out any competing claim.
    let doc_a = a.store.resource(candidate.assignment_uid).unwrap();
    assert_eq!(doc_a.status.phase, "committed");
    assert_eq!(doc_a.resource_version, 3);
    let steal = a
        .store
        .claim_assignment(
            PEER_B,
            Uuid::now_v7(),
            &MachineId::parse(PEER_A).unwrap(),
            ClaimAssignment {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 3,
                attempt_uid: Uuid::now_v7(),
                claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                now_ms: T0 + 60_000,
            },
        )
        .unwrap_err();
    assert_eq!(steal.code(), "conflict");
    let wrong_peer = a
        .store
        .claim_assignment(
            PEER_C,
            Uuid::now_v7(),
            &MachineId::parse(PEER_A).unwrap(),
            ClaimAssignment {
                uid: candidate.assignment_uid,
                requester_peer: PEER_C.into(),
                expected_version: 3,
                attempt_uid: Uuid::now_v7(),
                claim_ttl_ms: DEFAULT_CLAIM_TTL_MS,
                now_ms: T0 + 60_000,
            },
        )
        .unwrap_err();
    assert_eq!(wrong_peer.code(), "forbidden");

    // 2. Network returns 5 s later (local reservation still valid): B recovers via lookup_effect
    // and starts EXACTLY ONE holder.
    let mut origin = MockOrigin {
        store_a: &mut a.store,
        authority_a: MachineId::parse(PEER_A).unwrap(),
        requester: PEER_B.into(),
        origin_clock_ms: T0 + 5_000,
        drop_commit_reply: false,
    };
    let started = ctrl
        .reconcile_claim(
            &b.store,
            &candidate,
            cap_ok,
            T0 + 5_000,
            &mut origin,
            |au, f| {
                spawns.push((au, f));
                Ok(format!("holder-{au}"))
            },
        )
        .unwrap();
    assert_eq!(
        started,
        ClaimOutcome::Started {
            attempt_uid,
            fence: 1,
            holder_uid: format!("holder-{attempt_uid}"),
        }
    );
    assert_eq!(spawns, vec![(attempt_uid, 1)]);
    assert_eq!(
        b.store
            .remote_reservation(attempt_uid)
            .unwrap()
            .unwrap()
            .phase,
        "consumed"
    );

    // 3. Reconciling again never spawns a second process.
    let again = ctrl
        .reconcile_claim(
            &b.store,
            &candidate,
            cap_ok,
            T0 + 6_000,
            &mut origin,
            |au, f| {
                spawns.push((au, f));
                Ok("duplicate-holder".into())
            },
        )
        .unwrap();
    assert_eq!(
        again,
        ClaimOutcome::AlreadyRunning {
            attempt_uid,
            fence: 1,
            holder_uid: format!("holder-{attempt_uid}"),
        }
    );
    assert_eq!(spawns.len(), 1);
}

/// Acceptance #2: If B's local reservation expires after A committed `commit_start`, B MUST
/// re-admit capacity on B before spawning — waiting when capacity is absent and spawning once with
/// the original committed `(attempt_uid, fence)` when capacity returns.
#[test]
fn expired_local_reservation_after_commit_requires_readmission_before_spawn() {
    let mut a = TempStore::new("readmit-a");
    let b = TempStore::new("readmit-b");
    b.store.set_peer_quota(PEER_A, 1024, 2).unwrap();

    let candidate = setup_offer(&mut a.store);
    let ctrl = ClaimController::new(PEER_B);
    let cap_ok = LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };
    let cap_low = LocalCapacity {
        available_bytes: Some(64 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };

    let mut spawns = 0usize;
    let mut origin = MockOrigin {
        store_a: &mut a.store,
        authority_a: MachineId::parse(PEER_A).unwrap(),
        requester: PEER_B.into(),
        origin_clock_ms: T0,
        drop_commit_reply: true,
    };
    let cut = ctrl
        .reconcile_claim(&b.store, &candidate, cap_ok, T0, &mut origin, |_, _| {
            spawns += 1;
            Ok("h1".into())
        })
        .unwrap();
    let ClaimOutcome::CommitUncertain {
        attempt_uid, fence, ..
    } = cut
    else {
        panic!("expected CommitUncertain, got {cut:?}");
    };
    assert_eq!(spawns, 0);

    // 45 s later (> 30 s reservation TTL), network is back, but B currently has low free RAM.
    let t_expired = T0 + 45_000;
    let mut origin = MockOrigin {
        store_a: &mut a.store,
        authority_a: MachineId::parse(PEER_A).unwrap(),
        requester: PEER_B.into(),
        origin_clock_ms: t_expired,
        drop_commit_reply: false,
    };
    let waiting = ctrl
        .reconcile_claim(
            &b.store,
            &candidate,
            cap_low,
            t_expired,
            &mut origin,
            |_, _| {
                spawns += 1;
                Ok("should-not-spawn".into())
            },
        )
        .unwrap();
    assert_eq!(
        waiting,
        ClaimOutcome::WaitingReAdmission {
            attempt_uid,
            fence,
            reason: WaitReason::CapacityMemory {
                requested_bytes: candidate.memory_bytes,
                available_bytes: 64 * 1024 * 1024,
            },
        }
    );
    assert_eq!(spawns, 0);
    // Old expired reservation was released, while committed attempt remains intact.
    assert_eq!(
        b.store
            .remote_reservation(attempt_uid)
            .unwrap()
            .unwrap()
            .phase,
        "released"
    );
    assert_eq!(
        b.store
            .remote_attempt_for_assignment(PEER_A, candidate.assignment_uid)
            .unwrap()
            .unwrap()
            .phase,
        RemoteAttemptPhase::Committed
    );

    // Capacity frees up -> B re-admits, holds/consumes fresh reservation, and spawns ONCE with the
    // original committed attempt_uid and fence.
    let started = ctrl
        .reconcile_claim(
            &b.store,
            &candidate,
            cap_ok,
            t_expired + 5_000,
            &mut origin,
            |au, f| {
                assert_eq!(au, attempt_uid);
                assert_eq!(f, fence);
                spawns += 1;
                Ok(format!("holder-readmitted-{au}"))
            },
        )
        .unwrap();
    assert_eq!(
        started,
        ClaimOutcome::Started {
            attempt_uid,
            fence,
            holder_uid: format!("holder-readmitted-{attempt_uid}"),
        }
    );
    assert_eq!(spawns, 1);
    assert_eq!(
        b.store
            .remote_reservation(attempt_uid)
            .unwrap()
            .unwrap()
            .phase,
        "consumed"
    );
}

/// Claim window expiration on A's clock rejects stale `commit_start` and allows a later claim
/// with strictly incremented `fence`.
#[test]
fn claim_expiry_increments_fence_and_rejects_stale_commit_start() {
    let mut a = TempStore::new("fence-a");
    let authority = MachineId::parse(PEER_A).unwrap();
    let candidate = setup_offer(&mut a.store);

    let attempt1 = Uuid::now_v7();
    let claim1 = a
        .store
        .claim_assignment(
            PEER_B,
            Uuid::now_v7(),
            &authority,
            ClaimAssignment {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 1,
                attempt_uid: attempt1,
                claim_ttl_ms: 30_000,
                now_ms: T0,
            },
        )
        .unwrap();
    assert_eq!(claim1.fence, 1);
    assert_eq!(claim1.resource_version, 2);

    // A's clock advances past claim_until_ms -> stale commit_start is refused with deadline_expired.
    let err = a
        .store
        .commit_assignment_start(
            PEER_B,
            Uuid::now_v7(),
            &authority,
            CommitStart {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 2,
                attempt_uid: attempt1,
                fence: 1,
                now_ms: T0 + 30_001,
            },
        )
        .unwrap_err();
    assert_eq!(err.code(), "deadline_expired");

    // Re-claim after expiry allocates strictly increasing fence = 2.
    let attempt2 = Uuid::now_v7();
    let claim2 = a
        .store
        .claim_assignment(
            PEER_B,
            Uuid::now_v7(),
            &authority,
            ClaimAssignment {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 2,
                attempt_uid: attempt2,
                claim_ttl_ms: 30_000,
                now_ms: T0 + 31_000,
            },
        )
        .unwrap();
    assert_eq!(claim2.fence, 2);
    assert_eq!(claim2.resource_version, 3);

    // Stale attempt1/fence1 commit_start fails with conflict; attempt2/fence2 succeeds.
    let stale_err = a
        .store
        .commit_assignment_start(
            PEER_B,
            Uuid::now_v7(),
            &authority,
            CommitStart {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 3,
                attempt_uid: attempt1,
                fence: 1,
                now_ms: T0 + 32_000,
            },
        )
        .unwrap_err();
    assert_eq!(stale_err.code(), "conflict");

    let commit2 = a
        .store
        .commit_assignment_start(
            PEER_B,
            Uuid::now_v7(),
            &authority,
            CommitStart {
                uid: candidate.assignment_uid,
                requester_peer: PEER_B.into(),
                expected_version: 3,
                attempt_uid: attempt2,
                fence: 2,
                now_ms: T0 + 32_000,
            },
        )
        .unwrap();
    assert_eq!(commit2.fence, 2);
    assert_eq!(commit2.resource_version, 4);
}
