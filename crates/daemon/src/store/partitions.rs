//! Durable SQLite store for partitioned shared-work topics, consumer group leases, fenced
//! offsets, and read-only historical replay (A18, A24 · P24a / #170, F3 / #551).
//!
//! Invariants enforced at the database and store layer:
//! - Topics may be workspace-scoped or isolated per `run_uid` (`storage_key = run:<uid>:<name>`).
//! - Optional `max_messages` cap enforced atomically before inserting a new message (idempotent
//!   retries of an already-stored `message_uid` still succeed with `deduplicated = true`).
//! - Strict local ordering per `(topic, partition, offset)` with idempotent `message_uid`
//!   deduplication (`bus_partition_messages`).
//! - Unkeyed routing persists `rr_seq` in `bus_topics`, so round-robin survives reopening the bus.
//! - Independent `(consumer, lease_generation, committed_offset)` per `(topic, group_name,
//!   partition)` (`bus_group_leases`): reassigning a partition bumps `lease_generation`,
//!   invalidating stale consumer acks without touching any other group.
//! - Historical `tail` and `replay` are strictly read-only and never modify any group's offset.

use super::{Store, db_err};
use poimen_domain::bus::{
    MAX_TOPIC_PARTITIONS, PartitionAckRejection, PartitionLeaseState, route_partition,
    validate_partition_ack, validate_payload, validate_topic_slug,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    created_at_ms   INTEGER NOT NULL,
    run_uid         TEXT NOT NULL DEFAULT '',
    logical_name    TEXT NOT NULL DEFAULT '',
    max_messages    INTEGER CHECK (max_messages IS NULL OR max_messages >= 1),
    owner_only      INTEGER NOT NULL DEFAULT 1 CHECK (owner_only IN (0, 1))
) STRICT;

CREATE TABLE IF NOT EXISTS bus_partition_messages (
    topic         TEXT NOT NULL REFERENCES bus_topics(topic),
    partition     INTEGER NOT NULL CHECK (partition >= 0),
    offset        INTEGER NOT NULL CHECK (offset >= 1),
    message_uid   TEXT NOT NULL UNIQUE,
    subtask_key   TEXT,
    payload       TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    sender        TEXT NOT NULL DEFAULT '',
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

CREATE TABLE IF NOT EXISTS bus_group_members (
    topic        TEXT NOT NULL REFERENCES bus_topics(topic),
    group_name   TEXT NOT NULL,
    consumer     TEXT NOT NULL,
    joined_at_ms INTEGER NOT NULL,
    PRIMARY KEY (topic, group_name, consumer)
) STRICT;
";

/// Idempotent column migration for databases created before #551.
pub(super) fn migrate(conn: &Connection) -> io::Result<()> {
    let mut drop_triggers = Vec::new();
    for (table, col, ddl) in [
        (
            "bus_topics",
            "run_uid",
            "ALTER TABLE bus_topics ADD COLUMN run_uid TEXT NOT NULL DEFAULT ''",
        ),
        (
            "bus_topics",
            "logical_name",
            "ALTER TABLE bus_topics ADD COLUMN logical_name TEXT NOT NULL DEFAULT ''",
        ),
        (
            "bus_topics",
            "max_messages",
            "ALTER TABLE bus_topics ADD COLUMN max_messages INTEGER",
        ),
        (
            "bus_topics",
            "owner_only",
            "ALTER TABLE bus_topics ADD COLUMN owner_only INTEGER NOT NULL DEFAULT 1",
        ),
        (
            "bus_partition_messages",
            "sender",
            "ALTER TABLE bus_partition_messages ADD COLUMN sender TEXT NOT NULL DEFAULT ''",
        ),
    ] {
        let present: bool = conn
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"),
                [col],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !present {
            conn.execute(ddl, []).map_err(db_err)?;
            if !drop_triggers.contains(&table) {
                drop_triggers.push(table);
            }
        }
    }
    for table in drop_triggers {
        for verb in ["insert", "update", "delete"] {
            conn.execute(&format!("DROP TRIGGER IF EXISTS log_{table}_{verb}"), [])
                .map_err(db_err)?;
        }
    }
    Ok(())
}

/// Build the internal SQLite topic key. Run-scoped topics live in an isolated namespace
/// (`run:<uuid>:<name>`) so concurrent runs never share offsets, leases, or message caps.
pub fn scoped_topic_key(run_uid: Option<Uuid>, name: &str) -> Result<String, PartitionError> {
    validate_topic_slug(name).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
    Ok(match run_uid {
        Some(uid) => format!("run:{uid}:{name}"),
        None => name.to_owned(),
    })
}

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
    LimitReached {
        topic: String,
        limit: u32,
    },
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
            Self::LimitReached { topic, limit } => write!(
                f,
                "topic '{topic}' reached its limit of {limit} messages: stop publishing and report what is unresolved"
            ),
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

/// Persisted topic metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicRecord {
    pub topic: String,
    pub workspace: String,
    pub owner: String,
    pub partition_count: u32,
    pub rr_seq: u64,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_uid: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<u32>,
    #[serde(default)]
    pub owner_only: bool,
}

/// Summary row returned by `topic list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicSummary {
    pub topic: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_uid: Option<Uuid>,
    pub owner: String,
    pub partition_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<u32>,
    pub owner_only: bool,
    pub messages_count: u64,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtask_key: Option<String>,
    pub payload: String,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sender: String,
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

/// A polled message paired with the active `lease_generation` required for fenced acks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolledMessage {
    pub topic: String,
    pub group_name: String,
    pub partition: u32,
    pub offset: u64,
    pub lease_generation: u64,
    pub message_uid: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtask_key: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sender: String,
    pub payload: String,
    pub created_at_ms: i64,
}

/// Result of subscribing a consumer to a topic group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionState {
    pub topic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_uid: Option<Uuid>,
    pub group: String,
    pub consumer: String,
    pub members: Vec<String>,
    pub leases: Vec<GroupLease>,
}

/// Lag and lease summary for one partition inside a consumer group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionLag {
    pub partition: u32,
    pub consumer: String,
    pub lease_generation: u64,
    pub committed_offset: u64,
    pub latest_offset: u64,
    pub lag: u64,
}

/// Consumer group summary returned by `topic groups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSummary {
    pub group: String,
    pub members: Vec<String>,
    pub partitions: Vec<PartitionLag>,
    pub total_lag: u64,
}

/// Result of publishing a work item onto a partitioned topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    pub message: PartitionMessage,
    /// `true` when `message_uid` was already recorded (idempotent deduplication: no new process).
    pub deduplicated: bool,
}

fn logical_name(storage_key: &str, stored_logical: &str) -> String {
    if !stored_logical.is_empty() {
        return stored_logical.to_owned();
    }
    if let Some(rest) = storage_key.strip_prefix("run:")
        && let Some((_, name)) = rest.split_once(':')
    {
        return name.to_owned();
    }
    storage_key.to_owned()
}

fn parse_run_uid(raw: &str) -> rusqlite::Result<Option<Uuid>> {
    if raw.is_empty() {
        Ok(None)
    } else {
        Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| rusqlite::Error::InvalidQuery)
    }
}

fn parse_topic_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TopicRecord> {
    let key: String = row.get(0)?;
    let run_raw: String = row.get(6)?;
    let stored_logical: String = row.get(7)?;
    let max_raw: Option<i64> = row.get(8)?;
    let owner_only: i64 = row.get(9)?;
    Ok(TopicRecord {
        topic: logical_name(&key, &stored_logical),
        workspace: row.get(1)?,
        owner: row.get(2)?,
        partition_count: row.get::<_, i64>(3)? as u32,
        rr_seq: row.get::<_, i64>(4)? as u64,
        created_at_ms: row.get(5)?,
        run_uid: parse_run_uid(&run_raw)?,
        max_messages: max_raw.map(|v| v as u32),
        owner_only: owner_only != 0,
    })
}

fn parse_msg_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PartitionMessage> {
    let storage_key: String = row.get(0)?;
    let uid_s: String = row.get(3)?;
    let message_uid = Uuid::parse_str(&uid_s).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(PartitionMessage {
        topic: logical_name(&storage_key, ""),
        partition: row.get::<_, i64>(1)? as u32,
        offset: row.get::<_, i64>(2)? as u64,
        message_uid,
        subtask_key: row.get(4)?,
        payload: row.get(5)?,
        created_at_ms: row.get(6)?,
        sender: row.get(7)?,
    })
}

fn parse_lease_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupLease> {
    let storage_key: String = row.get(0)?;
    Ok(GroupLease {
        topic: logical_name(&storage_key, ""),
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
        self.create_scoped_bus_topic(
            topic,
            workspace,
            None,
            owner,
            partition_count,
            None,
            true,
            now_ms,
        )
    }

    /// Create a workspace-scoped or run-isolated topic with optional `max_messages` cap (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn create_scoped_bus_topic(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        owner: &str,
        partition_count: u32,
        max_messages: Option<u32>,
        owner_only: bool,
        now_ms: i64,
    ) -> Result<TopicRecord, PartitionError> {
        let storage_key = scoped_topic_key(run_uid, name)?;
        validate_topic_slug(owner).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        if workspace.trim().is_empty() {
            return Err(PartitionError::InvalidInput("workspace is empty".into()));
        }
        if partition_count == 0 || partition_count > MAX_TOPIC_PARTITIONS {
            return Err(PartitionError::InvalidInput(format!(
                "partition_count must be 1..={MAX_TOPIC_PARTITIONS}"
            )));
        }
        if max_messages == Some(0) {
            return Err(PartitionError::InvalidInput(
                "max_messages must be >= 1".into(),
            ));
        }
        let run_str = run_uid.map(|u| u.to_string()).unwrap_or_default();
        let res = self.conn.execute(
            "INSERT INTO bus_topics
             (topic, workspace, owner, partition_count, rr_seq, created_at_ms, run_uid, logical_name, max_messages, owner_only)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9)",
            params![
                storage_key,
                workspace,
                owner,
                i64::from(partition_count),
                now_ms,
                run_str,
                name,
                max_messages.map(i64::from),
                i64::from(owner_only),
            ],
        );
        match res {
            Ok(_) => Ok(TopicRecord {
                topic: name.to_owned(),
                workspace: workspace.to_owned(),
                owner: owner.to_owned(),
                partition_count,
                rr_seq: 0,
                created_at_ms: now_ms,
                run_uid,
                max_messages,
                owner_only,
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(PartitionError::Conflict(format!(
                    "topic {name:?} already exists"
                )))
            }
            Err(e) => Err(PartitionError::from(db_err(e))),
        }
    }

    pub fn get_bus_topic(&self, storage_key: &str) -> Result<Option<TopicRecord>, PartitionError> {
        self.conn
            .query_row(
                "SELECT topic, workspace, owner, partition_count, rr_seq, created_at_ms,
                        run_uid, logical_name, max_messages, owner_only
                 FROM bus_topics WHERE topic = ?1",
                [storage_key],
                parse_topic_row,
            )
            .optional()
            .map_err(|e| PartitionError::from(db_err(e)))
    }

    /// List topics filtered by optional `workspace` and optional `run_uid`.
    pub fn list_bus_topics(
        &self,
        workspace: Option<&str>,
        run_uid: Option<Uuid>,
    ) -> Result<Vec<TopicSummary>, PartitionError> {
        let run_filter = run_uid.map(|u| u.to_string());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.topic, t.workspace, t.owner, t.partition_count, t.rr_seq, t.created_at_ms,
                        t.run_uid, t.logical_name, t.max_messages, t.owner_only,
                        (SELECT COUNT(*) FROM bus_partition_messages m WHERE m.topic = t.topic)
                 FROM bus_topics t
                 WHERE (?1 IS NULL OR t.workspace = ?1)
                   AND (?2 IS NULL OR t.run_uid = ?2)
                 ORDER BY t.created_at_ms ASC, t.topic ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![workspace, run_filter], |row| {
                let rec = parse_topic_row(row)?;
                let count = row.get::<_, i64>(10)? as u64;
                Ok(TopicSummary {
                    topic: rec.topic,
                    workspace: rec.workspace,
                    run_uid: rec.run_uid,
                    owner: rec.owner,
                    partition_count: rec.partition_count,
                    max_messages: rec.max_messages,
                    owner_only: rec.owner_only,
                    messages_count: count,
                    rr_seq: rec.rr_seq,
                    created_at_ms: rec.created_at_ms,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    fn require_topic_owner(
        &self,
        storage_key: &str,
        actor: &str,
    ) -> Result<TopicRecord, PartitionError> {
        let rec = self
            .get_bus_topic(storage_key)?
            .ok_or_else(|| PartitionError::NotFound(format!("unknown topic {storage_key:?}")))?;
        if rec.owner != actor {
            return Err(PartitionError::NotOwner {
                expected: rec.owner,
                got: actor.to_owned(),
            });
        }
        Ok(rec)
    }

    fn require_scoped_topic(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
    ) -> Result<(String, TopicRecord), PartitionError> {
        let storage_key = scoped_topic_key(run_uid, name)?;
        let rec = self
            .get_bus_topic(&storage_key)?
            .filter(|r| r.workspace == workspace && r.run_uid == run_uid)
            .ok_or_else(|| PartitionError::NotFound(format!("unknown topic {name:?}")))?;
        Ok((storage_key, rec))
    }

    /// Publish one work item onto `topic` as its authoritative `owner`.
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
        self.publish_into_record(
            topic,
            &rec,
            owner,
            message_uid,
            subtask_key,
            payload,
            now_ms,
        )
    }

    /// Publish to a workspace-scoped or run-isolated topic (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_scoped_message(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        sender: &str,
        message_uid: Uuid,
        subtask_key: Option<&str>,
        payload: &str,
        now_ms: i64,
    ) -> Result<PublishOutcome, PartitionError> {
        validate_topic_slug(sender).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        if let Some(id) = run_uid
            && self
                .get_event_run(id)?
                .is_some_and(|r| r.state.is_terminal())
        {
            return Err(PartitionError::InvalidInput(
                "event run has finished".into(),
            ));
        }
        if rec.owner_only && rec.owner != sender {
            return Err(PartitionError::NotOwner {
                expected: rec.owner,
                got: sender.to_owned(),
            });
        }
        self.publish_into_record(
            &storage_key,
            &rec,
            sender,
            message_uid,
            subtask_key,
            payload,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_into_record(
        &self,
        storage_key: &str,
        rec: &TopicRecord,
        sender: &str,
        message_uid: Uuid,
        subtask_key: Option<&str>,
        payload: &str,
        now_ms: i64,
    ) -> Result<PublishOutcome, PartitionError> {
        validate_payload(payload).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;

        // Idempotent deduplication by message_uid (checked before max_messages cap).
        if let Some((key,existing)) = self
            .conn
            .query_row(
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms, sender
                 FROM bus_partition_messages WHERE message_uid = ?1",
                [message_uid.to_string()],
                |r| Ok((r.get::<_,String>(0)?,parse_msg_row(r)?)),
            )
            .optional()
            .map_err(db_err)?
        {
            if key != storage_key || (rec.owner_only && rec.run_uid.is_some() && (existing.sender != sender || existing.payload != payload || existing.subtask_key.as_deref() != subtask_key)) {
                return Err(PartitionError::Conflict(
                    "message_uid already belongs to another topic".into(),
                ));
            }
            return Ok(PublishOutcome {
                message: existing,
                deduplicated: true,
            });
        }

        if rec.run_uid.is_some() && rec.owner_only {
            self.validate_route_message(storage_key, sender, subtask_key, payload, now_ms)?;
        }
        if let Some(limit) = rec.max_messages {
            let total: u64 = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM bus_partition_messages WHERE topic = ?1",
                    [storage_key],
                    |r| Ok(r.get::<_, i64>(0)? as u64),
                )
                .map_err(db_err)?;
            if total >= u64::from(limit) {
                let error = PartitionError::LimitReached {
                    topic: rec.topic.clone(),
                    limit,
                };
                if let Some(id) = rec.run_uid
                    && self
                        .get_event_run(id)?
                        .is_some_and(|r| !r.state.suppresses_wake())
                {
                    self.set_event_run_state(
                        id,
                        super::event_runs::EventRunState::Stalled,
                        Some(&error.to_string()),
                        now_ms,
                    )?;
                }
                return Err(error);
            }
        }

        let clean_key = subtask_key.filter(|k| !k.is_empty());
        let partition = route_partition(clean_key, rec.partition_count, rec.rr_seq)
            .ok_or_else(|| PartitionError::InvalidInput("cannot route partition".into()))?;

        // Atomic savepoint ensures rr_seq and message insert succeed together or roll back cleanly.
        self.conn
            .execute_batch("SAVEPOINT poimen_topic_publish")
            .map_err(db_err)?;
        let write_res = (|| -> Result<u64, PartitionError> {
            if clean_key.is_none() {
                self.conn
                    .execute(
                        "UPDATE bus_topics SET rr_seq = rr_seq + 1 WHERE topic = ?1",
                        [storage_key],
                    )
                    .map_err(db_err)?;
            }

            let next_offset: u64 = self
                .conn
                .query_row(
                    "SELECT COALESCE(MAX(offset), 0) + 1 FROM bus_partition_messages
                     WHERE topic = ?1 AND partition = ?2",
                    params![storage_key, i64::from(partition)],
                    |r| Ok(r.get::<_, i64>(0)? as u64),
                )
                .map_err(db_err)?;

            self.conn
                .execute(
                    "INSERT INTO bus_partition_messages
                     (topic, partition, offset, message_uid, subtask_key, payload, created_at_ms, sender)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        storage_key,
                        i64::from(partition),
                        next_offset as i64,
                        message_uid.to_string(),
                        clean_key,
                        payload,
                        now_ms,
                        sender,
                    ],
                )
                .map_err(db_err)?;
            if let Some(id) = rec.run_uid {
                self.conn
                    .execute(
                        "UPDATE event_pattern_runs SET updated_at_ms=?2 WHERE run_uid=?1",
                        params![id.to_string(), now_ms],
                    )
                    .map_err(db_err)?;
            }
            Ok(next_offset)
        })();
        let next_offset = match write_res {
            Ok(off) => {
                self.conn
                    .execute_batch("RELEASE SAVEPOINT poimen_topic_publish")
                    .map_err(db_err)?;
                off
            }
            Err(e) => {
                let _ = self.conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT poimen_topic_publish; RELEASE SAVEPOINT poimen_topic_publish",
                );
                return Err(e);
            }
        };

        Ok(PublishOutcome {
            message: PartitionMessage {
                topic: rec.topic.clone(),
                partition,
                offset: next_offset,
                message_uid,
                subtask_key: clean_key.map(str::to_owned),
                payload: payload.to_owned(),
                created_at_ms: now_ms,
                sender: sender.to_owned(),
            },
            deduplicated: false,
        })
    }

    /// Assign or reassign `(topic, group_name, partition)` to `consumer` as the topic's `owner`.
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
        self.upsert_partition_lease(topic, &rec, group_name, partition, consumer, now_ms, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_partition_lease(
        &self,
        storage_key: &str,
        rec: &TopicRecord,
        group_name: &str,
        partition: u32,
        consumer: &str,
        now_ms: i64,
        bump_if_same: bool,
    ) -> Result<GroupLease, PartitionError> {
        validate_topic_slug(group_name).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        validate_topic_slug(consumer).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        if partition >= rec.partition_count {
            return Err(PartitionError::InvalidInput(format!(
                "partition {partition} out of range 0..{}",
                rec.partition_count
            )));
        }

        if let Some(existing) = self.get_group_lease(storage_key, group_name, partition)? {
            if !bump_if_same && existing.consumer == consumer {
                return Ok(existing);
            }
            let next_gen = existing.lease_generation.saturating_add(1);
            self.conn
                .execute(
                    "UPDATE bus_group_leases
                     SET consumer = ?4, lease_generation = ?5, updated_at_ms = ?6
                     WHERE topic = ?1 AND group_name = ?2 AND partition = ?3",
                    params![
                        storage_key,
                        group_name,
                        i64::from(partition),
                        consumer,
                        next_gen as i64,
                        now_ms,
                    ],
                )
                .map_err(db_err)?;
            Ok(GroupLease {
                topic: rec.topic.clone(),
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
                    params![storage_key, group_name, i64::from(partition), consumer, now_ms],
                )
                .map_err(db_err)?;
            Ok(GroupLease {
                topic: rec.topic.clone(),
                group_name: group_name.to_owned(),
                partition,
                consumer: consumer.to_owned(),
                lease_generation: 1,
                committed_offset: 0,
                updated_at_ms: now_ms,
            })
        }
    }

    fn resolve_consumer_group(
        &self,
        storage_key: &str,
        consumer: &str,
        explicit: Option<&str>,
    ) -> Result<String, PartitionError> {
        if let Some(g) = explicit.filter(|s| !s.is_empty()) {
            validate_topic_slug(g).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
            return Ok(g.to_owned());
        }
        // Inherit any group the consumer already belongs to on this topic (avoids duplicate groups).
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT group_name FROM bus_group_members
                 WHERE topic = ?1 AND consumer = ?2
                 ORDER BY joined_at_ms ASC LIMIT 1",
                params![storage_key, consumer],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(group) = existing {
            return Ok(group);
        }
        let from_lease: Option<String> = self
            .conn
            .query_row(
                "SELECT group_name FROM bus_group_leases
                 WHERE topic = ?1 AND consumer = ?2
                 ORDER BY partition ASC LIMIT 1",
                params![storage_key, consumer],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        Ok(from_lease.unwrap_or_else(|| consumer.to_owned()))
    }

    /// Join a consumer group and deterministically balance all partitions across its members (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn subscribe_group_member(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        consumer: &str,
        group_name: Option<&str>,
        now_ms: i64,
    ) -> Result<SubscriptionState, PartitionError> {
        validate_topic_slug(consumer).map_err(|e| PartitionError::InvalidInput(e.to_string()))?;
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        let group = self.resolve_consumer_group(&storage_key, consumer, group_name)?;

        self.conn
            .execute(
                "INSERT OR IGNORE INTO bus_group_members (topic, group_name, consumer, joined_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![storage_key, group, consumer, now_ms],
            )
            .map_err(db_err)?;

        let mut stmt = self
            .conn
            .prepare(
                "SELECT consumer FROM bus_group_members
                 WHERE topic = ?1 AND group_name = ?2
                 ORDER BY consumer ASC",
            )
            .map_err(db_err)?;
        let members: Vec<String> = stmt
            .query_map(params![storage_key, group], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;

        let mut owned_leases = Vec::new();
        for p in 0..rec.partition_count {
            let assignee = &members[(p as usize) % members.len()];
            let lease = self.upsert_partition_lease(
                &storage_key,
                &rec,
                &group,
                p,
                assignee,
                now_ms,
                false,
            )?;
            if lease.consumer == consumer {
                owned_leases.push(lease);
            }
        }

        Ok(SubscriptionState {
            topic: rec.topic,
            run_uid: rec.run_uid,
            group,
            consumer: consumer.to_owned(),
            members,
            leases: owned_leases,
        })
    }

    pub fn get_group_lease(
        &self,
        storage_key: &str,
        group_name: &str,
        partition: u32,
    ) -> Result<Option<GroupLease>, PartitionError> {
        self.conn
            .query_row(
                "SELECT topic, group_name, partition, consumer, lease_generation, committed_offset, updated_at_ms
                 FROM bus_group_leases
                 WHERE topic = ?1 AND group_name = ?2 AND partition = ?3",
                params![storage_key, group_name, i64::from(partition)],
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

    /// Poll uncommitted messages across the partitions leased to `consumer` in `group` (#551).
    /// When `expected_lease_generation` is provided, every matched lease is fenced atomically
    /// against that generation (rejecting stale workers after a rebalance or reopen).
    #[allow(clippy::too_many_arguments)]
    pub fn poll_consumer_messages(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        consumer: &str,
        group_name: Option<&str>,
        partition: Option<u32>,
        expected_lease_generation: Option<u64>,
        limit: usize,
    ) -> Result<Vec<PolledMessage>, PartitionError> {
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        let group = self.resolve_consumer_group(&storage_key, consumer, group_name)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let leases: Vec<GroupLease> = if let Some(p) = partition {
            if p >= rec.partition_count {
                return Err(PartitionError::InvalidInput(format!(
                    "partition {p} out of range 0..{}",
                    rec.partition_count
                )));
            }
            let lease = self
                .get_group_lease(&storage_key, &group, p)?
                .ok_or_else(|| {
                    PartitionError::NotFound("no lease for (topic, group, partition)".into())
                })?;
            if let Some(expected_gen) = expected_lease_generation
                && lease.lease_generation != expected_gen
            {
                return Err(PartitionError::StaleLease {
                    expected_generation: lease.lease_generation,
                    got_generation: expected_gen,
                });
            }
            if lease.consumer != consumer {
                return Err(PartitionError::WrongConsumer {
                    expected_consumer: lease.consumer,
                    got_consumer: consumer.to_owned(),
                });
            }
            vec![lease]
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT topic, group_name, partition, consumer, lease_generation, committed_offset, updated_at_ms
                     FROM bus_group_leases
                     WHERE topic = ?1 AND group_name = ?2 AND consumer = ?3
                     ORDER BY partition ASC",
                )
                .map_err(db_err)?;
            let found = stmt
                .query_map(params![storage_key, group, consumer], parse_lease_row)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            if let Some(expected_gen) = expected_lease_generation {
                if found.is_empty() {
                    return Err(PartitionError::StaleLease {
                        expected_generation: 0,
                        got_generation: expected_gen,
                    });
                }
                for lease in &found {
                    if lease.lease_generation != expected_gen {
                        return Err(PartitionError::StaleLease {
                            expected_generation: lease.lease_generation,
                            got_generation: expected_gen,
                        });
                    }
                }
            }
            found
        };

        let mut out = Vec::new();
        for lease in leases {
            if out.len() >= limit {
                break;
            }
            let remaining = limit - out.len();
            let msgs = self.replay_partition_messages(
                &storage_key,
                lease.partition,
                lease.committed_offset.saturating_add(1),
                remaining,
            )?;
            for m in msgs {
                out.push(PolledMessage {
                    topic: rec.topic.clone(),
                    group_name: lease.group_name.clone(),
                    partition: m.partition,
                    offset: m.offset,
                    lease_generation: lease.lease_generation,
                    message_uid: m.message_uid,
                    subtask_key: m.subtask_key,
                    sender: m.sender,
                    payload: m.payload,
                    created_at_ms: m.created_at_ms,
                });
            }
        }
        out.sort_by_key(|m| (m.created_at_ms, m.partition, m.offset));
        out.truncate(limit);
        Ok(out)
    }

    /// Commit `offset` for `(topic, group_name, partition)` fenced by `(consumer, lease_generation)`.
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

        let updated = self
            .conn
            .execute(
                "UPDATE bus_group_leases
                 SET committed_offset = ?4, updated_at_ms = ?5
                 WHERE topic = ?1 AND group_name = ?2 AND partition = ?3
                   AND lease_generation = ?6 AND consumer = ?7",
                params![
                    topic,
                    group_name,
                    i64::from(partition),
                    new_offset as i64,
                    now_ms,
                    lease_generation as i64,
                    consumer,
                ],
            )
            .map_err(db_err)?;
        if updated == 0 {
            let current = self.get_group_lease(topic, group_name, partition)?;
            return Err(PartitionError::StaleLease {
                expected_generation: current.map(|l| l.lease_generation).unwrap_or(0),
                got_generation: lease_generation,
            });
        }
        lease.committed_offset = new_offset;
        lease.updated_at_ms = now_ms;
        Ok(lease)
    }

    /// Scoped ack helper resolving the consumer's group and enforcing lease fencing (#551).
    #[allow(clippy::too_many_arguments)]
    pub fn ack_consumer_offset(
        &self,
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
        let (storage_key, _) = self.require_scoped_topic(name, workspace, run_uid)?;
        let group = self.resolve_consumer_group(&storage_key, consumer, group_name)?;
        let lease_gen = match lease_generation {
            Some(g) => g,
            None => {
                self.get_group_lease(&storage_key, &group, partition)?
                    .ok_or_else(|| {
                        PartitionError::NotFound("no lease for (topic, group, partition)".into())
                    })?
                    .lease_generation
            }
        };
        self.ack_partition_offset(
            &storage_key,
            &group,
            partition,
            consumer,
            lease_gen,
            offset,
            now_ms,
        )
    }

    /// Independent read-only historical replay from `from_offset` (inclusive).
    pub fn replay_partition_messages(
        &self,
        storage_key: &str,
        partition: u32,
        from_offset: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        let rec = self
            .get_bus_topic(storage_key)?
            .ok_or_else(|| PartitionError::NotFound(format!("unknown topic {storage_key:?}")))?;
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
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms, sender
                 FROM bus_partition_messages
                 WHERE topic = ?1 AND partition = ?2 AND offset >= ?3
                 ORDER BY offset ASC
                 LIMIT ?4",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![
                    storage_key,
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

    /// Read-only replay across one partition or all partitions of a scoped topic (#551).
    pub fn replay_scoped_messages(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: Option<u32>,
        from_offset: u64,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(p) = partition {
            return self.replay_partition_messages(&storage_key, p, from_offset, limit);
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms, sender
                 FROM bus_partition_messages
                 WHERE topic = ?1 AND offset >= ?2
                 ORDER BY created_at_ms ASC, partition ASC, offset ASC
                 LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![storage_key, from_offset as i64, limit as i64],
                parse_msg_row,
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            let mut msg = r.map_err(db_err)?;
            msg.topic = rec.topic.clone();
            out.push(msg);
        }
        Ok(out)
    }

    /// Read-only tail of the latest `limit` messages on one partition or all partitions (#551).
    pub fn tail_scoped_messages(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: Option<u32>,
        limit: usize,
    ) -> Result<Vec<PartitionMessage>, PartitionError> {
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        if let Some(p) = partition
            && p >= rec.partition_count
        {
            return Err(PartitionError::InvalidInput(format!(
                "partition {p} out of range 0..{}",
                rec.partition_count
            )));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT topic, partition, offset, message_uid, subtask_key, payload, created_at_ms, sender
                 FROM bus_partition_messages
                 WHERE topic = ?1 AND (?2 IS NULL OR partition = ?2)
                 ORDER BY created_at_ms DESC, partition DESC, offset DESC
                 LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![storage_key, partition.map(i64::from), limit as i64],
                parse_msg_row,
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            let mut msg = r.map_err(db_err)?;
            msg.topic = rec.topic.clone();
            out.push(msg);
        }
        out.reverse();
        Ok(out)
    }

    /// Summarize consumer groups, members, partition leases, and lag for a topic (#551).
    pub fn topic_groups_summary(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
    ) -> Result<Vec<GroupSummary>, PartitionError> {
        let (storage_key, rec) = self.require_scoped_topic(name, workspace, run_uid)?;
        let mut latest_by_part = vec![0u64; rec.partition_count as usize];
        let mut latest_stmt = self
            .conn
            .prepare(
                "SELECT partition, COALESCE(MAX(offset), 0)
                 FROM bus_partition_messages
                 WHERE topic = ?1
                 GROUP BY partition",
            )
            .map_err(db_err)?;
        let latest_rows = latest_stmt
            .query_map([&storage_key], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as u64))
            })
            .map_err(db_err)?;
        for row in latest_rows {
            let (p, off) = row.map_err(db_err)?;
            if let Some(slot) = latest_by_part.get_mut(p) {
                *slot = off;
            }
        }

        let mut members_by_group: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut m_stmt = self
            .conn
            .prepare(
                "SELECT group_name, consumer FROM bus_group_members
                 WHERE topic = ?1 ORDER BY group_name ASC, consumer ASC",
            )
            .map_err(db_err)?;
        for row in m_stmt
            .query_map([&storage_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db_err)?
        {
            let (g, c) = row.map_err(db_err)?;
            members_by_group.entry(g).or_default().push(c);
        }

        let mut leases_by_group: BTreeMap<String, Vec<PartitionLag>> = BTreeMap::new();
        let mut l_stmt = self
            .conn
            .prepare(
                "SELECT group_name, partition, consumer, lease_generation, committed_offset
                 FROM bus_group_leases
                 WHERE topic = ?1 ORDER BY group_name ASC, partition ASC",
            )
            .map_err(db_err)?;
        for row in l_stmt
            .query_map([&storage_key], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as u32,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? as u64,
                    r.get::<_, i64>(4)? as u64,
                ))
            })
            .map_err(db_err)?
        {
            let (g, p, consumer, lease_generation, committed_offset) = row.map_err(db_err)?;
            let members = members_by_group.entry(g.clone()).or_default();
            if !members.contains(&consumer) {
                members.push(consumer.clone());
                members.sort();
            }
            let latest_offset = latest_by_part.get(p as usize).copied().unwrap_or(0);
            let lag = latest_offset.saturating_sub(committed_offset);
            leases_by_group.entry(g).or_default().push(PartitionLag {
                partition: p,
                consumer,
                lease_generation,
                committed_offset,
                latest_offset,
                lag,
            });
        }

        Ok(members_by_group
            .into_iter()
            .map(|(group, members)| {
                let partitions = leases_by_group.remove(&group).unwrap_or_default();
                let total_lag = partitions.iter().map(|p| p.lag).sum();
                GroupSummary {
                    group,
                    members,
                    partitions,
                    total_lag,
                }
            })
            .collect())
    }

    /// Return distinct consumer names holding active leases on `(storage_key, partition)`
    /// excluding `sender`, for waking idle subscribers upon publish (#551).
    pub fn partition_subscribers(
        &self,
        name: &str,
        workspace: &str,
        run_uid: Option<Uuid>,
        partition: u32,
        exclude_sender: &str,
    ) -> Result<Vec<String>, PartitionError> {
        let (storage_key, _) = self.require_scoped_topic(name, workspace, run_uid)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT consumer FROM bus_group_leases
                 WHERE topic = ?1 AND partition = ?2 AND consumer != ?3
                 ORDER BY consumer ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![storage_key, i64::from(partition), exclude_sender],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }
}
