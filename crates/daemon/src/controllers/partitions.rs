//! Partitioned shared-work controller (A18, A24 · P24a / #170, F3 / #551).
//!
//! Coordinates single-owner or workspace/run-scoped topics, keyed/round-robin partition routing,
//! `max_messages` limits, consumer-group lease generations with stale-ack fencing, and
//! independent read-only historical tail/replay.

use crate::store::Store;
use crate::store::partitions::{
    GroupLease, GroupSummary, PartitionError, PartitionMessage, PolledMessage, PublishOutcome,
    SubscriptionState, TopicRecord, TopicSummary,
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

    /// Register a workspace- or run-scoped topic with optional `max_messages` limit (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn create_scoped_topic(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        owner: &str,
        partition_count: u32,
        max_messages: Option<u32>,
        owner_only: bool,
        now_ms: i64,
    ) -> Result<TopicRecord, PartitionError> {
        store.create_scoped_bus_topic(
            name,
            workspace,
            run_uid,
            owner,
            partition_count,
            max_messages,
            owner_only,
            now_ms,
        )
    }

    /// List topics filtered by optional workspace and optional `run_uid`.
    pub fn list_topics(
        store: &Store,
        workspace: Option<&str>,
        run_uid: Option<Uuid>,
    ) -> Result<Vec<TopicSummary>, PartitionError> {
        store.list_bus_topics(workspace, run_uid)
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

    /// Publish to a workspace- or run-scoped topic with `max_messages` enforcement (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_scoped(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        sender: &str,
        message_uid: Uuid,
        subtask_key: Option<&str>,
        payload: &str,
        now_ms: i64,
    ) -> Result<PublishOutcome, PartitionError> {
        store.publish_scoped_message(
            name,
            workspace,
            run_uid,
            sender,
            message_uid,
            subtask_key,
            payload,
            now_ms,
        )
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

    /// Join a consumer group and balance partitions across its members (#551).
    pub fn subscribe(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        consumer: &str,
        group_name: Option<&str>,
        now_ms: i64,
    ) -> Result<SubscriptionState, PartitionError> {
        store.subscribe_group_member(name, workspace, run_uid, consumer, group_name, now_ms)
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

    /// Poll uncommitted messages across a consumer's leased partitions (#551), optionally fenced
    /// by `lease_generation` so a slow worker cannot read stale leases after rebalance/reopen.
    #[allow(clippy::too_many_arguments)]
    pub fn poll_consumer(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        consumer: &str,
        group_name: Option<&str>,
        partition: Option<u32>,
        lease_generation: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PolledMessage>, PartitionError> {
        store.poll_consumer_messages(
            name,
            workspace,
            run_uid,
            consumer,
            group_name,
            partition,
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

    /// Scoped ack resolving the consumer's group and enforcing lease fencing (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn ack_consumer(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        consumer: &str,
        group_name: Option<&str>,
        partition: u32,
        offset: u64,
        lease_generation: Option<u64>,
        now_ms: i64,
    ) -> Result<GroupLease, PartitionError> {
        store.ack_consumer_offset(
            name,
            workspace,
            run_uid,
            consumer,
            group_name,
            partition,
            offset,
            lease_generation,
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

    /// Scoped read-only replay across one partition or all partitions (#551).
    pub fn replay_scoped(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: Option<u32>,
        from_offset: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        store.replay_scoped_messages(name, workspace, run_uid, partition, from_offset, limit)
    }

    /// Read-only tail of the latest `limit` messages (#551).
    pub fn tail(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: Option<u32>,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        store.tail_scoped_messages(name, workspace, run_uid, partition, limit)
    }

    /// Consumer groups, members, leases, and lag summary for a topic (#551).
    pub fn groups(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
    ) -> Result<Vec<GroupSummary>, PartitionError> {
        store.topic_groups_summary(name, workspace, run_uid)
    }

    /// Active lease holders on `(name, partition)` excluding `sender`.
    pub fn subscribers_for_partition(
        store: &Store,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: u32,
        exclude_sender: &str,
    ) -> Result<Vec<String>, PartitionError> {
        store.partition_subscribers(name, workspace, run_uid, partition, exclude_sender)
    }
}
