//! Partitioned shared-work controller (A18, A24 · P24a / #170).
//!
//! Coordinates single-owner topics, keyed/round-robin partition routing, consumer-group lease
//! generations with stale-ack fencing, and independent read-only historical replay.

use crate::store::Store;
use crate::store::partitions::{
    GroupLease, PartitionError, PartitionMessage, PublishOutcome, TopicRecord,
};
use uuid::Uuid;

/// Controller facade over durable partitioned-work store operations.
pub struct PartitionController;

impl PartitionController {
    /// Register a topic with a single authoritative owner and fixed partition count (`1..=64`).
    pub fn create_topic(
        store: &Store,
        topic: &str,
        workspace: &str,
        owner: &str,
        partition_count: u32,
        now_ms: i64,
    ) -> Result<TopicRecord, PartitionError> {
        store.create_bus_topic(topic, workspace, owner, partition_count, now_ms)
    }

    /// Publish work to a topic (only accepted from the topic's owner; idempotent on `message_uid`).
    pub fn publish(
        store: &Store,
        topic: &str,
        owner: &str,
        message_uid: Uuid,
        subtask_key: Option<&str>,
        payload: &str,
        now_ms: i64,
    ) -> Result<PublishOutcome, PartitionError> {
        store.publish_partition_message(topic, owner, message_uid, subtask_key, payload, now_ms)
    }

    /// Assign or reassign a partition to a consumer within `group_name`, incrementing
    /// `lease_generation` so any late ack from the previous consumer is rejected.
    pub fn assign_consumer(
        store: &Store,
        topic: &str,
        owner: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        now_ms: i64,
    ) -> Result<GroupLease, PartitionError> {
        store.assign_partition_lease(topic, owner, group_name, partition, consumer, now_ms)
    }

    /// Poll uncommitted messages (`offset > committed_offset`) for an active lease holder.
    pub fn poll(
        store: &Store,
        topic: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        lease_generation: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        store.poll_partition_for_group(
            topic,
            group_name,
            partition,
            consumer,
            lease_generation,
            limit,
        )
    }

    /// Acknowledge processing through `offset` fenced by `(consumer, lease_generation)`.
    #[allow(clippy::too_many_arguments)]
    pub fn ack(
        store: &Store,
        topic: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        lease_generation: u64,
        offset: u64,
        now_ms: i64,
    ) -> Result<GroupLease, PartitionError> {
        store.ack_partition_offset(
            topic,
            group_name,
            partition,
            consumer,
            lease_generation,
            offset,
            now_ms,
        )
    }

    /// Independent read-only historical replay from `from_offset` (inclusive).
    /// Leaves every consumer group's active offset and lease completely untouched.
    pub fn replay(
        store: &Store,
        topic: &str,
        partition: u32,
        from_offset: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        store.replay_partition_messages(topic, partition, from_offset, limit)
    }
}
