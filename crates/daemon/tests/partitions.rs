//! Acceptance tests for partitioned shared work, single topic owner, consumer-group lease
//! generations, stale-ack fencing, independent group offsets, and read-only historical replay
//! (P24a / #170 · A18/A24).

use poimen_daemon::controllers::partitions::PartitionController;
use poimen_daemon::{PartitionError, Store};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use uuid::Uuid;

struct TempRuntime(PathBuf);
impl TempRuntime {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "poimen-partitions-test-{label}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Self(dir)
    }
}
impl Drop for TempRuntime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn consumer_change_rejects_stale_ack_and_replay_preserves_active_offset() {
    let rt = TempRuntime::new("stale-ack-replay");
    let store = Store::open(&rt.0).unwrap();

    // Single authoritative owner per topic.
    let topic =
        PartitionController::create_topic(&store, "build-jobs", "w1", "lead-a", 4, 1_000).unwrap();
    assert_eq!(topic.owner, "lead-a");
    assert_eq!(topic.partition_count, 4);

    // Non-owner cannot publish or assign leases.
    let unauthorized = PartitionController::publish(
        &store,
        "build-jobs",
        "stranger-b",
        Uuid::now_v7(),
        Some("subtask-1"),
        "nope",
        1_001,
    );
    assert!(matches!(unauthorized, Err(PartitionError::NotOwner { .. })));

    // Keyed messages for the same subtask always land on the same partition in strict local order.
    let uid1 = Uuid::now_v7();
    let uid2 = Uuid::now_v7();
    let uid3 = Uuid::now_v7();
    let m1 = PartitionController::publish(
        &store,
        "build-jobs",
        "lead-a",
        uid1,
        Some("repo-alpha"),
        "step-1",
        1_010,
    )
    .unwrap();
    let m2 = PartitionController::publish(
        &store,
        "build-jobs",
        "lead-a",
        uid2,
        Some("repo-alpha"),
        "step-2",
        1_020,
    )
    .unwrap();
    let m3 = PartitionController::publish(
        &store,
        "build-jobs",
        "lead-a",
        uid3,
        Some("repo-alpha"),
        "step-3",
        1_030,
    )
    .unwrap();
    let p = m1.message.partition;
    assert_eq!(m2.message.partition, p);
    assert_eq!(m3.message.partition, p);
    assert_eq!(m1.message.offset, 1);
    assert_eq!(m2.message.offset, 2);
    assert_eq!(m3.message.offset, 3);

    // Re-publishing the exact same message_uid is idempotent (deduplicated, same offset).
    let dup = PartitionController::publish(
        &store,
        "build-jobs",
        "lead-a",
        uid2,
        Some("repo-alpha"),
        "step-2",
        1_035,
    )
    .unwrap();
    assert!(dup.deduplicated);
    assert_eq!(dup.message.offset, 2);

    // Assign partition `p` in group `workers` to consumer `worker-1` (lease_generation = 1).
    let lease1 = PartitionController::assign_consumer(
        &store,
        "build-jobs",
        "lead-a",
        "workers",
        p,
        "worker-1",
        1_040,
    )
    .unwrap();
    assert_eq!(lease1.lease_generation, 1);
    assert_eq!(lease1.committed_offset, 0);

    // worker-1 polls and acks offset 1 cleanly.
    let batch1 =
        PartitionController::poll(&store, "build-jobs", "workers", p, "worker-1", 1, 10).unwrap();
    assert_eq!(batch1.len(), 3);
    let ack1 =
        PartitionController::ack(&store, "build-jobs", "workers", p, "worker-1", 1, 1, 1_050)
            .unwrap();
    assert_eq!(ack1.committed_offset, 1);

    // Reassign partition `p` in group `workers` to `worker-2`: generation bumps to 2, offset stays 1.
    let lease2 = PartitionController::assign_consumer(
        &store,
        "build-jobs",
        "lead-a",
        "workers",
        p,
        "worker-2",
        1_060,
    )
    .unwrap();
    assert_eq!(lease2.lease_generation, 2);
    assert_eq!(lease2.consumer, "worker-2");
    assert_eq!(lease2.committed_offset, 1);

    // Stale ack from old consumer `worker-1` with generation 1 MUST be rejected!
    let stale =
        PartitionController::ack(&store, "build-jobs", "workers", p, "worker-1", 1, 2, 1_070);
    assert!(matches!(
        stale,
        Err(PartitionError::StaleLease {
            expected_generation: 2,
            got_generation: 1
        })
    ));
    // Even if `worker-1` tries to forge generation 2, wrong consumer is rejected too!
    let forged =
        PartitionController::ack(&store, "build-jobs", "workers", p, "worker-1", 2, 2, 1_071);
    assert!(matches!(forged, Err(PartitionError::WrongConsumer { .. })));

    // Committed offset remained untouched at 1 after stale/forged attempts.
    assert_eq!(
        store
            .get_group_lease("build-jobs", "workers", p)
            .unwrap()
            .unwrap()
            .committed_offset,
        1
    );

    // New owner `worker-2` with generation 2 polls pending [2, 3] and commits offset 2.
    let batch2 =
        PartitionController::poll(&store, "build-jobs", "workers", p, "worker-2", 2, 10).unwrap();
    assert_eq!(
        batch2.iter().map(|m| m.offset).collect::<Vec<_>>(),
        vec![2, 3]
    );
    let ack2 =
        PartitionController::ack(&store, "build-jobs", "workers", p, "worker-2", 2, 2, 1_080)
            .unwrap();
    assert_eq!(ack2.committed_offset, 2);

    // Independent historical replay from offset 1 reads [1, 2, 3] and leaves active offset = 2 INTACT!
    let replayed = PartitionController::replay(&store, "build-jobs", p, 1, 10).unwrap();
    assert_eq!(
        replayed.iter().map(|m| m.offset).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let after_replay = store
        .get_group_lease("build-jobs", "workers", p)
        .unwrap()
        .unwrap();
    assert_eq!(after_replay.committed_offset, 2);
    assert_eq!(after_replay.lease_generation, 2);
    assert_eq!(after_replay.consumer, "worker-2");
}

#[test]
fn changing_partition_in_one_group_does_not_alter_other_groups_or_round_robin_and_survives_journal()
{
    let rt = TempRuntime::new("groups-rr-journal");
    let mut store = Store::open(&rt.0).unwrap();

    PartitionController::create_topic(&store, "events", "w1", "owner-1", 3, 2_000).unwrap();

    // Unkeyed messages rotate strictly round-robin across partitions 0, 1, 2, 0.
    let mut parts = Vec::new();
    for i in 0..6 {
        let out = PartitionController::publish(
            &store,
            "events",
            "owner-1",
            Uuid::now_v7(),
            None,
            &format!("job-{i}"),
            2_010 + i,
        )
        .unwrap();
        parts.push(out.message.partition);
    }
    assert_eq!(parts, vec![0, 1, 2, 0, 1, 2]);

    // Two independent consumer groups on partition 0: `group-a` and `group-b`.
    let ga1 = PartitionController::assign_consumer(
        &store, "events", "owner-1", "group-a", 0, "c-a1", 2_020,
    )
    .unwrap();
    let gb1 = PartitionController::assign_consumer(
        &store, "events", "owner-1", "group-b", 0, "c-b1", 2_021,
    )
    .unwrap();
    assert_eq!(ga1.lease_generation, 1);
    assert_eq!(gb1.lease_generation, 1);

    // Advance group-b to offset 1.
    PartitionController::ack(&store, "events", "group-b", 0, "c-b1", 1, 1, 2_030).unwrap();

    // Now reassign partition 0 in group-a (c-a1 -> c-a2) AND advance group-a to offset 2!
    let ga2 = PartitionController::assign_consumer(
        &store, "events", "owner-1", "group-a", 0, "c-a2", 2_040,
    )
    .unwrap();
    assert_eq!(ga2.lease_generation, 2);
    PartitionController::ack(&store, "events", "group-a", 0, "c-a2", 2, 2, 2_050).unwrap();

    // Verify group-b's lease generation, consumer, and offset were NOT altered!
    let gb_check = store
        .get_group_lease("events", "group-b", 0)
        .unwrap()
        .unwrap();
    assert_eq!(gb_check.consumer, "c-b1");
    assert_eq!(gb_check.lease_generation, 1);
    assert_eq!(gb_check.committed_offset, 1);

    // Group-b can still poll offset 2 and commit independently!
    let gb_next = PartitionController::poll(&store, "events", "group-b", 0, "c-b1", 1, 10).unwrap();
    assert_eq!(gb_next.len(), 1);
    assert_eq!(gb_next[0].offset, 2);
    let gb_done =
        PartitionController::ack(&store, "events", "group-b", 0, "c-b1", 1, 2, 2_060).unwrap();
    assert_eq!(gb_done.committed_offset, 2);

    // Journal rebuild preserves topics, partition messages, and group leases identically.
    let before_ga = store
        .get_group_lease("events", "group-a", 0)
        .unwrap()
        .unwrap();
    let before_gb = store
        .get_group_lease("events", "group-b", 0)
        .unwrap()
        .unwrap();
    let before_msgs = PartitionController::replay(&store, "events", 0, 1, 10).unwrap();
    store.rebuild_projection().unwrap();
    assert_eq!(
        store
            .get_group_lease("events", "group-a", 0)
            .unwrap()
            .unwrap(),
        before_ga
    );
    assert_eq!(
        store
            .get_group_lease("events", "group-b", 0)
            .unwrap()
            .unwrap(),
        before_gb
    );
    assert_eq!(
        PartitionController::replay(&store, "events", 0, 1, 10).unwrap(),
        before_msgs
    );
}
