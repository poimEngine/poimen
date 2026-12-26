use super::*;
use crate::PeerReads;
use crate::store::assignments::{
    ASSIGNMENT_MARK, AssignmentOffer, AssignmentPhase, FinishAssignment,
};
use poimen_domain::resource::{Mutation, Spec};
use poimen_domain::topology::{MachineId, WorkspaceId};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use uuid::Uuid;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PEER_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

struct TempStore {
    root: PathBuf,
    store: Mutex<Store>,
}

impl TempStore {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("poimen-pull-{label}-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&root).unwrap();
        Self {
            root,
            store: Mutex::new(store),
        }
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn machine(id: &str) -> MachineId {
    MachineId::parse(id).unwrap()
}

fn sample_offer(run_uid: Uuid, node_uid: Uuid, target: &str, memory_bytes: u64) -> AssignmentOffer {
    AssignmentOffer {
        uid: Uuid::now_v7(),
        workspace: "w1".into(),
        name: "T18-measure".into(),
        run_uid,
        node_uid,
        target: target.to_owned(),
        memory_bytes,
        cpu_millis: 1000,
        input_revision: Some("rev-1".into()),
    }
}

/// Acceptance #1: A offers work while B is offline; after compacting the change log (and also
/// after projection rebuild), B discovers the offer by listing ONLY its own assignments; C sees
/// nothing in its own target scope and cannot claim B's assignment on A or via PullController.
#[test]
fn offline_b_discovers_offer_after_compaction_and_c_cannot_claim() {
    let origin_a = TempStore::new("origin-a");
    let dest_b = TempStore::new("dest-b");
    let dest_c = TempStore::new("dest-c");
    let authority_a = machine(PEER_A);

    // A grants Assignment read access to both B and C so we prove target isolation even when C
    // has read access in the same workspace.
    {
        let store_a = origin_a.store.lock().unwrap();
        store_a
            .grant_peer(PEER_B, "w1", &[ASSIGNMENT_KIND.into()])
            .unwrap();
        store_a
            .grant_peer(PEER_C, "w1", &[ASSIGNMENT_KIND.into()])
            .unwrap();
    }

    // B offers a 1024 MiB / 2 sessions quota to A.
    dest_b
        .store
        .lock()
        .unwrap()
        .set_peer_quota(PEER_A, 1024, 2)
        .unwrap();
    // C also offers quota to A (so C's inability to claim comes strictly from target isolation,
    // not from zero quota).
    dest_c
        .store
        .lock()
        .unwrap()
        .set_peer_quota(PEER_A, 1024, 2)
        .unwrap();

    let mut reads_a = PeerReads::new(PEER_A);
    let epoch_a = origin_a.store.lock().unwrap().peer_epoch().unwrap();

    // B starts online, gets an initial Watch cursor, then goes offline.
    let mut pull_b = PullController::new(PEER_B);
    let cap_ok = LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };
    let pull_target = |epoch| PullOrigin {
        origin: PEER_A,
        workspace: "w1",
        permission_epoch: epoch,
        max_steps: 16,
    };
    let initial = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            cap_ok,
        )
        .unwrap();
    assert!(initial.decisions.is_empty());
    assert!(pull_b.projection().cursor(PEER_A).is_some());

    // While B is offline, A publishes an Assignment targeting B and several noise resources, then
    // compacts the change log so the original `added` event is gone from `changes`.
    let run_uid = Uuid::now_v7();
    let node_uid = Uuid::now_v7();
    let offer = sample_offer(run_uid, node_uid, PEER_B, 256 * 1024 * 1024);
    let assignment_uid = offer.uid;
    {
        let mut store_a = origin_a.store.lock().unwrap();
        let receipt = store_a
            .offer_assignment("placement", Uuid::now_v7(), &authority_a, offer)
            .unwrap();
        assert_eq!(receipt.uid, assignment_uid);
        assert_eq!(receipt.resource_version, 1);

        // Add unrelated noise writes and compact the entire log history.
        for i in 0..5 {
            store_a
                .create_resource(
                    "Task".into(),
                    authority_a.clone(),
                    WorkspaceId::new(1),
                    format!("noise-{i}"),
                    Spec::new(),
                )
                .unwrap();
        }
        let compacted = store_a.compact_changes(PEER_A, 0).unwrap();
        assert!(
            compacted >= 6,
            "expected compacted changes, got {compacted}"
        );
    }

    // B reconnects with its stale pre-compaction cursor: Watch returns cursor_expired,
    // PullController relists ONLY target=B, re-reads authoritatively, and reaches ReadyToClaim.
    let recovered = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            cap_ok,
        )
        .unwrap();
    assert!(
        recovered.sync.relists >= 1,
        "stale cursor after compaction must trigger relist"
    );
    assert_eq!(recovered.decisions.len(), 1);
    assert_eq!(
        recovered.decisions[0],
        (
            assignment_uid,
            PullDecision::ReadyToClaim(ClaimCandidate {
                origin: PEER_A.into(),
                assignment_uid,
                run_uid,
                node_uid,
                expected_version: 1,
                generation: 1,
                memory_bytes: 256 * 1024 * 1024,
                cpu_millis: 1000,
            })
        )
    );

    // A brand-new cold B coming online after compaction AND projection rebuild also discovers it.
    origin_a.store.lock().unwrap().rebuild_projection().unwrap();
    let mut cold_b = PullController::new(PEER_B);
    let from_cold = cold_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            cap_ok,
        )
        .unwrap();
    assert_eq!(from_cold.decisions.len(), 1);
    assert!(matches!(
        from_cold.decisions[0].1,
        PullDecision::ReadyToClaim(_)
    ));

    // Third machine C lists ONLY target=C -> sees zero offers.
    let mut pull_c = PullController::new(PEER_C);
    let report_c = pull_c
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_C, op),
            &dest_c.store.lock().unwrap(),
            cap_ok,
        )
        .unwrap();
    assert!(report_c.decisions.is_empty());

    // Even if C knows the exact assignment_uid and fetches the document directly, C's pull
    // controller rejects it as WrongTarget, and origin A refuses C's claim as forbidden.
    let raw_doc = origin_a
        .store
        .lock()
        .unwrap()
        .resource(assignment_uid)
        .unwrap();
    let c_decision = pull_c
        .evaluate_resource(
            PEER_A,
            assignment_uid,
            Some(&raw_doc),
            &dest_c.store.lock().unwrap(),
            cap_ok,
        )
        .unwrap();
    assert_eq!(
        c_decision,
        PullDecision::Rejected(PullRejection::WrongTarget)
    );

    let err_c = origin_a
        .store
        .lock()
        .unwrap()
        .authorize_assignment_claim(assignment_uid, PEER_C, 1)
        .unwrap_err();
    assert_eq!(err_c.code(), "forbidden");

    // B itself IS authorized on A for version 1, and wrong version is rejected with conflict.
    origin_a
        .store
        .lock()
        .unwrap()
        .authorize_assignment_claim(assignment_uid, PEER_B, 1)
        .unwrap();
    let stale_ver = origin_a
        .store
        .lock()
        .unwrap()
        .authorize_assignment_claim(assignment_uid, PEER_B, 2)
        .unwrap_err();
    assert_eq!(stale_ver.code(), "conflict");

    // The assignment stayed untouched on A throughout C's attempts.
    let final_doc = origin_a
        .store
        .lock()
        .unwrap()
        .resource(assignment_uid)
        .unwrap();
    assert_eq!(final_doc.status.phase, "offered");
    assert_eq!(final_doc.resource_version, 1);
}

/// Acceptance #2: Two concurrent placement decisions for the same `(run_uid, node_uid)` leave
/// exactly one active `Assignment` and reject the loser with `conflict`. Closing or expiring the
/// active offer unlocks a subsequent placement for the same node.
#[test]
fn concurrent_placement_decisions_leave_only_one_active_assignment() {
    let origin_a = Arc::new(TempStore::new("concurrent"));
    let run_uid = Uuid::now_v7();
    let node_uid = Uuid::now_v7();
    let barrier = Arc::new(Barrier::new(2));

    let run_offer = |target: &'static str, req_id: Uuid, uid: Uuid| {
        let origin = Arc::clone(&origin_a);
        let gate = Arc::clone(&barrier);
        thread::spawn(move || {
            let offer = AssignmentOffer {
                uid,
                workspace: "w1".into(),
                name: format!("place-{target}"),
                run_uid,
                node_uid,
                target: target.to_owned(),
                memory_bytes: 128 * 1024 * 1024,
                cpu_millis: 500,
                input_revision: None,
            };
            gate.wait();
            let mut store = origin.store.lock().unwrap();
            store.offer_assignment("placement", req_id, &machine(PEER_A), offer)
        })
    };

    let req_1 = Uuid::now_v7();
    let req_2 = Uuid::now_v7();
    let uid_1 = Uuid::now_v7();
    let uid_2 = Uuid::now_v7();

    let h1 = run_offer(PEER_B, req_1, uid_1);
    let h2 = run_offer(PEER_C, req_2, uid_2);
    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();

    let (winner, winner_req, winner_target, loser) = match (r1, r2) {
        (Ok(ok), Err(err)) => (ok, req_1, PEER_B, err),
        (Err(err), Ok(ok)) => (ok, req_2, PEER_C, err),
        other => panic!("expected exactly one winner and one conflict, got {other:?}"),
    };
    assert_eq!(loser.code(), "conflict");

    // Replaying the winner's request_id with identical payload is idempotent.
    let replay_offer = AssignmentOffer {
        uid: winner.uid,
        workspace: "w1".into(),
        name: format!("place-{winner_target}"),
        run_uid,
        node_uid,
        target: winner_target.to_owned(),
        memory_bytes: 128 * 1024 * 1024,
        cpu_millis: 500,
        input_revision: None,
    };
    let replayed = origin_a
        .store
        .lock()
        .unwrap()
        .offer_assignment("placement", winner_req, &machine(PEER_A), replay_offer)
        .unwrap();
    assert_eq!(replayed, winner);

    // Generic Create/Change cannot forge or mutate poimen_assignment resources.
    let mut forged = Spec::new();
    forged.insert(ASSIGNMENT_MARK.into(), json!("v1"));
    forged.insert("run_uid".into(), json!(run_uid));
    forged.insert("node_uid".into(), json!(node_uid));
    forged.insert("target".into(), json!(PEER_B));
    let forged_err = origin_a
        .store
        .lock()
        .unwrap()
        .create_resource(
            ASSIGNMENT_KIND.into(),
            machine(PEER_A),
            WorkspaceId::new(1),
            "forged".into(),
            forged,
        )
        .unwrap_err();
    assert_eq!(forged_err.code(), "invalid_transition");
    let mutate_err = origin_a
        .store
        .lock()
        .unwrap()
        .change_resource(
            winner.uid,
            &machine(PEER_A),
            winner.resource_version,
            Mutation::AddFinalizer("x".into()),
        )
        .unwrap_err();
    assert_eq!(mutate_err.code(), "invalid_transition");

    // Closing the active offer releases the slot so a later placement for the same node succeeds.
    let closed = origin_a
        .store
        .lock()
        .unwrap()
        .finish_assignment(
            "placement",
            Uuid::now_v7(),
            &machine(PEER_A),
            FinishAssignment {
                uid: winner.uid,
                expected_version: winner.resource_version,
                phase: AssignmentPhase::Expired,
                reason: "offer_expired".into(),
            },
        )
        .unwrap();
    assert_eq!(closed.resource_version, 2);

    let replacement = sample_offer(run_uid, node_uid, PEER_B, 128 * 1024 * 1024);
    let replacement_uid = replacement.uid;
    let placed_again = origin_a
        .store
        .lock()
        .unwrap()
        .offer_assignment("placement", Uuid::now_v7(), &machine(PEER_A), replacement)
        .unwrap();
    assert_eq!(placed_again.uid, replacement_uid);
    assert_eq!(placed_again.resource_version, 1);
}

/// Destination B re-reads authoritative state before deciding, enforces default zero quota,
/// persists quota/capacity waits across restarts, clears them when ready, and purges waits when
/// revoked.
#[test]
fn pull_re_reads_authoritative_state_and_persists_quota_and_capacity_waits() {
    let origin_a = TempStore::new("reread-a");
    let dest_b = TempStore::new("reread-b");
    let authority_a = machine(PEER_A);

    origin_a
        .store
        .lock()
        .unwrap()
        .grant_peer(PEER_B, "w1", &[ASSIGNMENT_KIND.into()])
        .unwrap();

    let run_uid = Uuid::now_v7();
    let node_uid = Uuid::now_v7();
    let req_bytes = 512 * 1024 * 1024;
    let offer = sample_offer(run_uid, node_uid, PEER_B, req_bytes);
    let assignment_uid = offer.uid;
    origin_a
        .store
        .lock()
        .unwrap()
        .offer_assignment("placement", Uuid::now_v7(), &authority_a, offer)
        .unwrap();

    let mut reads_a = PeerReads::new(PEER_A);
    let epoch_a = origin_a.store.lock().unwrap().peer_epoch().unwrap();
    let mut pull_b = PullController::new(PEER_B);

    let ample_local = LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };

    let pull_target = |epoch| PullOrigin {
        origin: PEER_A,
        workspace: "w1",
        permission_epoch: epoch,
        max_steps: 16,
    };
    // 1. Default quota is zero -> Wait(ZeroQuota), persisted in pull_waits.
    let r0 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            ample_local,
        )
        .unwrap();
    assert_eq!(
        r0.decisions,
        vec![(assignment_uid, PullDecision::Wait(WaitReason::ZeroQuota))]
    );
    let saved_wait = dest_b
        .store
        .lock()
        .unwrap()
        .pull_wait(PEER_A, assignment_uid)
        .unwrap()
        .unwrap();
    assert_eq!(saved_wait.reason, "zero_quota");
    assert_eq!(saved_wait.observed_version, 1);

    // 2. Quota memory too small (256 MiB < 512 MiB) -> Wait(QuotaMemory).
    dest_b
        .store
        .lock()
        .unwrap()
        .set_peer_quota(PEER_A, 256, 2)
        .unwrap();
    let r1 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            ample_local,
        )
        .unwrap();
    assert_eq!(
        r1.decisions,
        vec![(
            assignment_uid,
            PullDecision::Wait(WaitReason::QuotaMemory {
                requested_bytes: req_bytes,
                quota_remaining_bytes: 256 * 1024 * 1024,
            })
        )]
    );

    // 3. Quota allows 1024 MiB & 1 session, but 1 session already active -> Wait(QuotaSessions).
    dest_b
        .store
        .lock()
        .unwrap()
        .set_peer_quota(PEER_A, 1024, 1)
        .unwrap();
    let busy_sessions = LocalCapacity {
        available_bytes: Some(2 * 1024 * 1024 * 1024),
        active_sessions_for_origin: 1,
        used_bytes_for_origin: 0,
    };
    let r2 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            busy_sessions,
        )
        .unwrap();
    assert_eq!(
        r2.decisions,
        vec![(
            assignment_uid,
            PullDecision::Wait(WaitReason::QuotaSessions { active: 1, max: 1 })
        )]
    );

    // 4. Quota fits, but local host memory is unmeasurable (None) -> Wait(CapacityUnknown).
    let unknown_cap = LocalCapacity {
        available_bytes: None,
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };
    let r3 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            unknown_cap,
        )
        .unwrap();
    assert_eq!(
        r3.decisions,
        vec![(
            assignment_uid,
            PullDecision::Wait(WaitReason::CapacityUnknown)
        )]
    );

    // 5. Local available memory is measurable but below requested -> Wait(CapacityMemory),
    // and survives reopening B's Store.
    let tight_cap = LocalCapacity {
        available_bytes: Some(128 * 1024 * 1024),
        active_sessions_for_origin: 0,
        used_bytes_for_origin: 0,
    };
    let r4 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            tight_cap,
        )
        .unwrap();
    assert_eq!(
        r4.decisions,
        vec![(
            assignment_uid,
            PullDecision::Wait(WaitReason::CapacityMemory {
                requested_bytes: req_bytes,
                available_bytes: 128 * 1024 * 1024,
            })
        )]
    );
    let persisted = dest_b
        .store
        .lock()
        .unwrap()
        .pull_wait(PEER_A, assignment_uid)
        .unwrap()
        .unwrap();
    assert_eq!(persisted.reason, "capacity_wait");

    // 6. Capacity frees up -> ReadyToClaim and pull_wait is cleared.
    let r5 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            ample_local,
        )
        .unwrap();
    assert!(matches!(r5.decisions[0].1, PullDecision::ReadyToClaim(_)));
    assert!(
        dest_b
            .store
            .lock()
            .unwrap()
            .pull_wait(PEER_A, assignment_uid)
            .unwrap()
            .is_none()
    );

    // 7. Authoritative re-read catches a server-side phase change BEFORE B claims, even without
    // advancing Watch first!
    origin_a
        .store
        .lock()
        .unwrap()
        .finish_assignment(
            "placement",
            Uuid::now_v7(),
            &authority_a,
            FinishAssignment {
                uid: assignment_uid,
                expected_version: 1,
                phase: AssignmentPhase::Closed,
                reason: "cancelled_by_origin".into(),
            },
        )
        .unwrap();
    // Simulate B still holding a stale projection view while GetResource returns the closed row.
    let latest_doc = origin_a
        .store
        .lock()
        .unwrap()
        .resource(assignment_uid)
        .unwrap();
    let d_closed = pull_b
        .evaluate_resource(
            PEER_A,
            assignment_uid,
            Some(&latest_doc),
            &dest_b.store.lock().unwrap(),
            ample_local,
        )
        .unwrap();
    assert_eq!(
        d_closed,
        PullDecision::NotOffered {
            phase: "closed".into()
        }
    );

    // 8. Re-offer a new assignment, record a wait, then revoke B on A -> Forbidden purges both
    // projection and stored pull_waits for A.
    let offer2 = sample_offer(run_uid, node_uid, PEER_B, req_bytes);
    let uid2 = offer2.uid;
    origin_a
        .store
        .lock()
        .unwrap()
        .offer_assignment("placement", Uuid::now_v7(), &authority_a, offer2)
        .unwrap();
    let r6 = pull_b
        .reconcile_origin(
            pull_target(epoch_a),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            tight_cap,
        )
        .unwrap();
    assert!(
        r6.decisions
            .iter()
            .any(|(id, d)| *id == uid2 && matches!(d, PullDecision::Wait(_)))
    );
    assert!(
        dest_b
            .store
            .lock()
            .unwrap()
            .pull_wait(PEER_A, uid2)
            .unwrap()
            .is_some()
    );

    origin_a
        .store
        .lock()
        .unwrap()
        .revoke_peer(PEER_B, None)
        .unwrap();
    let epoch_after = origin_a.store.lock().unwrap().peer_epoch().unwrap();
    let err = pull_b
        .reconcile_origin(
            pull_target(epoch_after),
            |op| reads_a.handle(&origin_a.store, PEER_B, op),
            &dest_b.store.lock().unwrap(),
            ample_local,
        )
        .unwrap_err();
    assert_eq!(err, Error::Forbidden);
    assert!(pull_b.projection().snapshot().is_empty());
    assert!(
        dest_b
            .store
            .lock()
            .unwrap()
            .pull_waits(Some(PEER_A))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn pull_wait_survives_store_reopen() {
    let root = std::env::temp_dir().join(format!("poimen-pull-persist-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&root).unwrap();
    let uid = Uuid::now_v7();
    {
        let store = Store::open(&root).unwrap();
        store
            .record_pull_wait(&PullWait {
                origin: PEER_A.into(),
                assignment_uid: uid,
                observed_version: 3,
                memory_bytes: 512 * 1024 * 1024,
                reason: "zero_quota".into(),
                updated_at_ms: 1_700_000_000_000,
            })
            .unwrap();
    }
    let reopened = Store::open(&root).unwrap();
    let loaded = reopened.pull_wait(PEER_A, uid).unwrap().unwrap();
    assert_eq!(loaded.observed_version, 3);
    assert_eq!(loaded.memory_bytes, 512 * 1024 * 1024);
    assert_eq!(loaded.reason, "zero_quota");
    drop(reopened);
    let _ = std::fs::remove_dir_all(&root);
}
