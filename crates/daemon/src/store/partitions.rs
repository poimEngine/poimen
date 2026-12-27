//! Durable SQLite store for partitioned shared-work topics, consumer group leases, fenced
//! offsets, and read-only historical replay (A18, A24 · P24a / #170).
//!
//! Invariants enforced at the database and store layer:
//! - One authoritative `owner` per topic (`bus_topics`).
//! - Strict local ordering per `(topic, partition, offset)` with idempotent `message_uid`
//!   deduplication (`bus_partition_messages`).
//! - Independent `(consumer, lease_generation, committed_offset)` per `(topic, group_name,
//!   partition)` (`bus_group_leases`): reassigning a partition bumps `lease_generation`,
//!   invalidating stale consumer acks without touching any other group.
//! - Historical `replay` is strictly read-only and never modifies any group's active offset or lease.

use super::{Store, db_err};
use poimen_domain::bus::{
    MAX_TOPIC_PARTITIONS, PartitionAckRejection, PartitionLeaseState, route_partition,
    validate_partition_ack, validate_payload, validate_topic_slug,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bus_topics (
    topic           TEXT PRIMARY KEY,
    workspace       TEXT NOT NULL,
    owner           TEXT NOT NULL,
    partition_count INTEGER NOT NULL CHECK (partition_count >= 1 AND partition_count <= 64),
    rr_seq          INTEGER NOT NULL DEFAULT 0 CHECK (rr_seq >= 0),
    created_at_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS bus_partition_messages (
    topic         TEXT NOT NULL REFERENCES bus_topics(topic),
    partition     INTEGER NOT NULL CHECK (partition >= 0),
    offset        INTEGER NOT NULL CHECK (offset >= 1),
    message_uid   TEXT NOT NULL UNIQUE,
    subtask_key   TEXT,
    payload       TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (topic, partition, offset)
) STRICT;

CREATE TABLE IF NOT EXISTS bus_group_leases (
    topic            TEXT NOT NULL REFERENCES bus_topics(topic),
    group_name       TEXT NOT NULL,
    partition        INTEGER NOT NULL CHECK (partition >= 0),
    consumer         TEXT NOT NULL,
    lease_generation INTEGER NOT NULL CHECK (lease_generation >= 1),
    committed_offset INTEGER NOT NULL DEFAULT 0 CHECK (committed_offset >= 0),
    updated_at_ms    INTEGER NOT NULL,
    PRIMARY KEY (topic, group_name, partition)
) STRICT;
";

/// Errors from partitioned topic and consumer-group operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionError {
    InvalidInput(String),
    NotFound(String),
    NotOwner {
        expected: String,
        got: String,
    },
    Conflict(String),
    StaleLease {
        expected_generation: u64,
        got_generation: u64,
    },
    WrongConsumer {
        expected_consumer: String,
        got_consumer: String,
    },
    OffsetBeyondHead {
        latest: u64,
        got: u64,
    },
    Storage(String),
}

impl fmt::Display for PartitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(m) => write!(f, "invalid input: {m}"),
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::NotOwner { expected, got } => {
                write!(f, "topic owned by {expected:?}, not {got:?}")
            }
            Self::Conflict(m) => write!(f, "conflict: {m}"),
            Self::StaleLease {
                expected_generation,
                got_generation,
            } => write!(
                f,
                "stale lease generation {got_generation} (current is {expected_generation})"
            ),
            Self::WrongConsumer {
                expected_consumer,
                got_consumer,
            } => write!(
                f,
                "partition assigned to {expected_consumer:?}, not {got_consumer:?}"
            ),
            Self::OffsetBeyondHead { latest, got } => {
                write!(f, "ack offset {got} exceeds latest published {latest}")
            }
            Self::Storage(m) => write!(f, "storage error: {m}"),
        }
    }
}

impl std::error::Error for PartitionError {}

impl From<io::Error> for PartitionError {
    fn from(e: io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

/// Persisted topic owned by one authoritative owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicRecord {
    pub topic: String,
    pub workspace: String,
    pub owner: String,
    pub partition_count: u32,
    pub rr_seq: u64,
    pub created_at_ms: i64,
}

/// One message stored in strict offset order within `(topic, partition)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMessage {
    pub topic: String,
    pub partition: u32,
    pub offset: u64,
    pub message_uid: Uuid,
    pub subtask_key: Option<String>,
    pub payload: String,
    pub created_at_ms: i64,
}

/// Persisted consumer assignment, lease generation, and committed offset for `(topic, group, partition)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupLease {
    pub topic: String,
    pub group_name: String,
    pub partition: u32,
    pub consumer: String,
    pub lease_generation: u64,
    pub committed_offset: u64,
    pub updated_at_ms: i64,
}

/// Result of publishing a work item onto a partitioned topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    pub message: PartitionMessage,
    /// `true` when `message_uid` was already recorded (idempotent deduplication: no new process).
    pub deduplicated: bool,
}

fn parse_topic_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TopicRecord> {
    Ok(TopicRecord {
        topic: row.get(0)?,
        workspace: row.get(1)?,
        owner: row.get(2)?,
        partition_count: row.get::<_, i64>(3)? as u32,
        rr_seq: row.get::<_, i64>(4)? as u64,
        created_at_ms: row.get(5)?,
    })
}

fn parse_msg_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PartitionMessage> {
    let uid_s: String = row.get(3)?;
    let message_uid = Uuid::parse_str(&uid_s).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(PartitionMessage {
        topic: row.get(0)?,
        partition: row.get::<_, i64>(1)? as u32,
        offset: row.get::<_, i64>(2)? as u64,
        message_uid,
        subtask_key: row.get(4)?,
        payload: row.get(5)?,
        created_at_ms: row.get(6)?,
    })
}

fn parse_lease_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupLease> {
    Ok(GroupLease {
        topic: row.get(0)?,
        group_name: row.get(1)?,
        partition: row.get::<_, i64>(2)? as u32,
        consumer: row.get(3)?,
        lease_generation: row.get::<_, i64>(4)? as u64,
        committed_offset: row.get::<_, i64>(5)? as u64,
        updated_at_ms: row.get(6)?,
    })
}

impl Store {
    /// Create a partitioned topic owned by a single authoritative `owner` (A18).
    pub fn create_bus_topic(
        &self,
        topic: &str,
        workspace: &str,
        owner: &str,
        partition_count: u32,
        now_ms: i64,
    ) -> Result<TopicRecord, PartitionError> {
        validate_topic_slug(topic).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        validate_topic_slug(owner).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        if workspace.trim().is_empty() {
            return Err(PartitionError::InvalidInput("workspace is empty".into()));
        }
        if partition_count == 0 || partition_count > MAX_TOPIC_PARTITIONS {
            return Err(PartitionError::InvalidInput(format!(
                "partition_count must be 1..={MAX_TOPIC_PARTITIONS}"
            )));
        }
        let res = self.conn.execute(
            "INSERT INTO bus_topics (topic, workspace, owner, partition_count, rr_seq, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)",
            params![topic, workspace, owner, i64::from(partition_count), now_ms],
        );
        match res {
            Ok(_) => Ok(TopicRecord {
                topic: topic.to_owned(),
                workspace: workspace.to_owned(),
                owner: owner.to_owned(),
                partition_count,
                rr_seq: 0,
                created_at_ms: now_ms,
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(PartitionError::Conflict(format!(
                    "topic {topic:?} already exists"
                )))
            }
            Err(e) => Err(PartitionError::from(db_err(e))),
        }
    }

    pub fn get_bus_topic(&self, topic: &str) -> Result<Option<TopicRecord>, PartitionError> {
        self.conn
            .query_row(
                "SELECT topic, workspace, owner, partition_count, rr_seq, created_at_ms
                 FROM bus_topics WHERE topic = ?1",
                [topic],
                parse_topic_row,
            )
            .optional()
            .map_err(|e| PartitionError::from(db_err(e)))
    }

    fn require_topic_owner(&self, topic: &str, actor: &str) -> Result<TopicRecord, PartitionError> {
        let rec = self
            .get_bus_topic(topic)?
            .ok_or_else(|| PartitionError::NotFound(format!("unknown topic {topic:?}")))?;
        if rec.owner != actor {
            return Err(PartitionError::NotOwner {
                expected: rec.owner,
                got: actor.to_owned(),
            });
        }
        Ok(rec)
    }

    /// Publish one work item onto `topic` as its authoritative `owner`.
    /// - Keyed items (`subtask_key = Some(...)`) route deterministically to one partition for
    ///   local ordering; unkeyed items rotate round-robin (`rr_seq`).
    /// - Repeating the same `message_uid` returns the existing message with `deduplicated = true`.
    pub fn publish_partition_message(
        &self,
        topic: &str,
        owner: &str,
        message_uid: Uuid,
        subtask_key: Option<&str>,
        payload: &str,
        now_ms: i64,
    ) -> Result<PublishOutcome, PartitionError> {
        let rec = self.require_topic_owner(topic, owner)?;
        validate_payload(payload).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;

        // Idempotent deduplication by message_uid (never duplicate work or spawn twice).
        if let Some(existing) = self
            .conn
            .query_row(
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms
                 FROM bus_partition_messages WHERE message_uid = ?1",
                [message_uid.to_string()],
                parse_msg_row,
            )
            .optional()
            .map_err(db_err)?
        {
            if existing.topic != topic {
                return Err(PartitionError::Conflict(
                    "message_uid already belongs to another topic".into(),
                ));
            }
            return Ok(PublishOutcome {
                message: existing,
                deduplicated: true,
            });
        }

        let clean_key = subtask_key.filter(|k| !k.is_empty());
        let partition = route_partition(clean_key, rec.partition_count, rec.rr_seq)
            .ok_or_else(|| PartitionError::InvalidInput("cannot route partition".into()))?;
        if clean_key.is_none() {
            self.conn
                .execute(
                    "UPDATE bus_topics SET rr_seq = rr_seq + 1 WHERE topic = ?1",
                    [topic],
                )
                .map_err(db_err)?;
        }

        let next_offset: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(offset), 0) + 1 FROM bus_partition_messages
                 WHERE topic = ?1 AND partition = ?2",
                params![topic, i64::from(partition)],
                |r| Ok(r.get::<_, i64>(0)? as u64),
            )
            .map_err(db_err)?;

        self.conn
            .execute(
                "INSERT INTO bus_partition_messages
                 (topic, partition, offset, message_uid, subtask_key, payload, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    topic,
                    i64::from(partition),
                    next_offset as i64,
                    message_uid.to_string(),
                    clean_key,
                    payload,
                    now_ms,
                ],
            )
            .map_err(db_err)?;

        Ok(PublishOutcome {
            message: PartitionMessage {
                topic: topic.to_owned(),
                partition,
                offset: next_offset,
                message_uid,
                subtask_key: clean_key.map(str::to_owned),
                payload: payload.to_owned(),
                created_at_ms: now_ms,
            },
            deduplicated: false,
        })
    }

    /// Assign or reassign `(topic, group_name, partition)` to `consumer` as the topic's `owner`.
    /// Every reassignment bumps `lease_generation` monotonically (`+1`), invalidating any stale
    /// acks from previous consumers while preserving `committed_offset` and leaving all other
    /// consumer groups completely untouched (A18 / P24a).
    pub fn assign_partition_lease(
        &self,
        topic: &str,
        owner: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        now_ms: i64,
    ) -> Result<GroupLease, PartitionError> {
        let rec = self.require_topic_owner(topic, owner)?;
        validate_topic_slug(group_name).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        validate_topic_slug(consumer).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        if partition >= rec.partition_count {
            return Err(PartitionError::InvalidInput(format!(
                "partition {partition} out of range 0..{}",
                rec.partition_count
            )));
        }

        if let Some(existing) = self.get_group_lease(topic, group_name, partition)? {
            let next_gen = existing.lease_generation.saturating_add(1);
            self.conn
                .execute(
                    "UPDATE bus_group_leases
                     SET consumer = ?4, lease_generation = ?5, updated_at_ms = ?6
                     WHERE topic = ?1 AND group_name = ?2 AND partition = ?3",
                    params![
                        topic,
                        group_name,
                        i64::from(partition),
                        consumer,
                        next_gen as i64,
                        now_ms,
                    ],
                )
                .map_err(db_err)?;
            Ok(GroupLease {
                topic: topic.to_owned(),
                group_name: group_name.to_owned(),
                partition,
                consumer: consumer.to_owned(),
                lease_generation: next_gen,
                committed_offset: existing.committed_offset,
                updated_at_ms: now_ms,
            })
        } else {
            self.conn
                .execute(
                    "INSERT INTO bus_group_leases
                     (topic, group_name, partition, consumer, lease_generation, committed_offset, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, 1, 0, ?5)",
                    params![topic, group_name, i64::from(partition), consumer, now_ms],
                )
                .map_err(db_err)?;
            Ok(GroupLease {
                topic: topic.to_owned(),
                group_name: group_name.to_owned(),
                partition,
                consumer: consumer.to_owned(),
                lease_generation: 1,
                committed_offset: 0,
                updated_at_ms: now_ms,
            })
        }
    }

    pub fn get_group_lease(
        &self,
        topic: &str,
        group_name: &str,
        partition: u32,
    ) -> Result<Option<GroupLease>, PartitionError> {
        self.conn
            .query_row(
                "SELECT topic, group_name, partition, consumer, lease_generation, committed_offset, updated_at_ms
                 FROM bus_group_leases
                 WHERE topic = ?1 AND group_name = ?2 AND partition = ?3",
                params![topic, group_name, i64::from(partition)],
                parse_lease_row,
            )
            .optional()
            .map_err(|e| PartitionError::from(db_err(e)))
    }

    /// Fetch pending messages strictly after `committed_offset` for the assigned consumer/lease.
    pub fn poll_partition_for_group(
        &self,
        topic: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        lease_generation: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        let lease = self
            .get_group_lease(topic, group_name, partition)?
            .ok_or_else(|| {
                PartitionError::NotFound("no lease for (topic, group, partition)".into())
            })?;
        if lease.lease_generation != lease_generation {
            return Err(PartitionError::StaleLease {
                expected_generation: lease.lease_generation,
                got_generation: lease_generation,
            });
        }
        if lease.consumer != consumer {
            return Err(PartitionError::WrongConsumer {
                expected_consumer: lease.consumer,
                got_consumer: consumer.to_owned(),
            });
        }
        self.replay_partition_messages(
            topic,
            partition,
            lease.committed_offset.saturating_add(1),
            limit,
        )
    }

    /// Commit `offset` for `(topic, group_name, partition)` fenced by `(consumer, lease_generation)`.
    /// Rejects stale generations or wrong consumers without mutating `committed_offset` (A18 / #170).
    #[allow(clippy::too_many_arguments)]
    pub fn ack_partition_offset(
        &self,
        topic: &str,
        group_name: &str,
        partition: u32,
        consumer: &str,
        lease_generation: u64,
        offset: u64,
        now_ms: i64,
    ) -> Result<GroupLease, PartitionError> {
        let mut lease = self
            .get_group_lease(topic, group_name, partition)?
            .ok_or_else(|| {
                PartitionError::NotFound("no lease for (topic, group, partition)".into())
            })?;
        let latest_offset: u64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(offset), 0) FROM bus_partition_messages
                 WHERE topic = ?1 AND partition = ?2",
                params![topic, i64::from(partition)],
                |r| Ok(r.get::<_, i64>(0)? as u64),
            )
            .map_err(db_err)?;

        let state = PartitionLeaseState {
            consumer: lease.consumer.clone(),
            lease_generation: lease.lease_generation,
            committed_offset: lease.committed_offset,
        };
        let new_offset =
            validate_partition_ack(&state, consumer, lease_generation, offset, latest_offset)
                .map_err(|rej| match rej {
                    PartitionAckRejection::StaleGeneration { expected, got } => {
                        PartitionError::StaleLease {
                            expected_generation: expected,
                            got_generation: got,
                        }
                    }
                    PartitionAckRejection::WrongConsumer { expected, got } => {
                        PartitionError::WrongConsumer {
                            expected_consumer: expected,
                            got_consumer: got,
                        }
                    }
                    PartitionAckRejection::OffsetBeyondHead { latest, got } => {
                        PartitionError::OffsetBeyondHead { latest, got }
                    }
                })?;

        self.conn
            .execute(
                "UPDATE bus_group_leases
                 SET committed_offset = ?4, updated_at_ms = ?5
                 WHERE topic = ?1 AND group_name = ?2 AND partition = ?3 AND lease_generation = ?6",
                params![
                    topic,
                    group_name,
                    i64::from(partition),
                    new_offset as i64,
                    now_ms,
                    lease_generation as i64,
                ],
            )
            .map_err(db_err)?;
        lease.committed_offset = new_offset;
        lease.updated_at_ms = now_ms;
        Ok(lease)
    }

    /// Independent read-only historical replay from `from_offset` (inclusive).
    /// NEVER mutates any group's `committed_offset`, `consumer`, or `lease_generation` (A18 / #170).
    pub fn replay_partition_messages(
        &self,
        topic: &str,
        partition: u32,
        from_offset: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        let rec = self
            .get_bus_topic(topic)?
            .ok_or_else(|| PartitionError::NotFound(format!("unknown topic {topic:?}")))?;
        if partition >= rec.partition_count {
            return Err(PartitionError::InvalidInput(format!(
                "partition {partition} out of range 0..{}",
                rec.partition_count
            )));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms
                 FROM bus_partition_messages
                 WHERE topic = ?1 AND partition = ?2 AND offset >= ?3
                 ORDER BY offset ASC
                 LIMIT ?4",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![
                    topic,
                    i64::from(partition),
                    from_offset as i64,
                    limit as i64
                ],
                parse_msg_row,
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }
}
