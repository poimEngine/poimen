//! Durable SQLite store for UTC schedules and unique-key occurrences (A10, A24 · P24 / #169).
//!
//! Guarantees enforced directly at the database layer:
//! - `PRIMARY KEY (schedule_uid, generation, scheduled_at_ms)` ensures the same scheduled UTC
//!   instant + generation can NEVER launch more than one `Run`.
//! - `CREATE UNIQUE INDEX idx_schedule_one_active_run` prevents overlapping runs for the same
//!   schedule.
//! - Updating cron/template bumps `generation` for future occurrences while preserving any active
//!   run; disabling a schedule stops future fires while keeping in-flight work intact.

use super::{Store, db_err};
use crate::scheduler::cron::{CronError, CronExpr};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS schedules (
    uid           TEXT PRIMARY KEY,
    workspace     TEXT NOT NULL,
    name          TEXT NOT NULL,
    generation    INTEGER NOT NULL CHECK (generation >= 1),
    cron_expr     TEXT NOT NULL,
    enabled       INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    next_fire_ms  INTEGER,
    template_json TEXT NOT NULL CHECK (json_valid(template_json)),
    updated_at_ms INTEGER NOT NULL,
    UNIQUE(workspace, name)
) STRICT;

CREATE TABLE IF NOT EXISTS schedule_occurrences (
    schedule_uid    TEXT NOT NULL REFERENCES schedules(uid),
    generation      INTEGER NOT NULL CHECK (generation >= 1),
    scheduled_at_ms INTEGER NOT NULL,
    run_uid         TEXT,
    status          TEXT NOT NULL CHECK (status IN (
        'reserved', 'running', 'succeeded', 'failed', 'cancelled',
        'skipped_missed', 'skipped_overlap', 'skipped_disabled'
    )),
    reason          TEXT,
    created_at_ms   INTEGER NOT NULL,
    updated_at_ms   INTEGER NOT NULL,
    PRIMARY KEY (schedule_uid, generation, scheduled_at_ms)
) STRICT;

CREATE INDEX IF NOT EXISTS idx_schedule_next_fire
    ON schedules (enabled, next_fire_ms)
    WHERE enabled = 1 AND next_fire_ms IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_schedule_one_active_run
    ON schedule_occurrences (schedule_uid)
    WHERE status IN ('reserved', 'running');
";

/// Errors from schedule persistence or validation.
#[derive(Debug)]
pub enum ScheduleError {
    InvalidCron(CronError),
    InvalidTemplate(String),
    NotFound,
    Conflict(String),
    Storage(io::Error),
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCron(e) => write!(f, "invalid UTC cron: {e}"),
            Self::InvalidTemplate(m) => write!(f, "invalid schedule template: {m}"),
            Self::NotFound => f.write_str("schedule not found"),
            Self::Conflict(m) => write!(f, "schedule conflict: {m}"),
            Self::Storage(e) => write!(f, "storage error: {e}"),
        }
    }
}

impl std::error::Error for ScheduleError {}

impl From<CronError> for ScheduleError {
    fn from(e: CronError) -> Self {
        Self::InvalidCron(e)
    }
}

impl From<io::Error> for ScheduleError {
    fn from(e: io::Error) -> Self {
        Self::Storage(e)
    }
}

/// Lifecycle state of one scheduled occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OccurrenceStatus {
    Reserved,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    SkippedMissed,
    SkippedOverlap,
    SkippedDisabled,
}

impl OccurrenceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::SkippedMissed => "skipped_missed",
            Self::SkippedOverlap => "skipped_overlap",
            Self::SkippedDisabled => "skipped_disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "reserved" => Some(Self::Reserved),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "skipped_missed" => Some(Self::SkippedMissed),
            "skipped_overlap" => Some(Self::SkippedOverlap),
            "skipped_disabled" => Some(Self::SkippedDisabled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Reserved | Self::Running)
    }
}

/// Persisted UTC schedule definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub uid: Uuid,
    pub workspace: String,
    pub name: String,
    pub generation: u64,
    pub cron_expr: String,
    pub enabled: bool,
    pub next_fire_ms: Option<i64>,
    pub template_json: String,
    pub updated_at_ms: i64,
}

/// Persisted scheduled occurrence keyed uniquely by `(schedule_uid, generation, scheduled_at_ms)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccurrenceRecord {
    pub schedule_uid: Uuid,
    pub generation: u64,
    pub scheduled_at_ms: i64,
    pub run_uid: Option<Uuid>,
    pub status: OccurrenceStatus,
    pub reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Input to create a new UTC schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSchedule {
    pub uid: Uuid,
    pub workspace: String,
    pub name: String,
    pub cron_expr: String,
    pub enabled: bool,
    pub template_json: String,
}

/// Result of attempting to reserve a unique occurrence before launching its `Run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveOutcome {
    /// Newly reserved with `run_uid`; caller is the sole owner authorized to start the `Run`.
    Reserved { run_uid: Uuid },
    /// Exact `(schedule_uid, generation, scheduled_at_ms)` was already persisted; never create a second `Run`.
    AlreadyRecorded { existing: OccurrenceRecord },
    /// Another occurrence of the same schedule is still active (`reserved`/`running`); overlap prevented.
    Overlap { active_run_uid: Option<Uuid> },
    /// Schedule is disabled; no new run may start.
    Disabled,
}

fn validate_template(raw: &str) -> Result<(), ScheduleError> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| ScheduleError::InvalidTemplate(format!("must be valid JSON: {e}")))?;
    if !val.is_object() {
        return Err(ScheduleError::InvalidTemplate(
            "template must be a JSON object".into(),
        ));
    }
    Ok(())
}

fn parse_schedule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRecord> {
    let uid_s: String = row.get(0)?;
    let uid = Uuid::parse_str(&uid_s).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(ScheduleRecord {
        uid,
        workspace: row.get(1)?,
        name: row.get(2)?,
        generation: row.get::<_, i64>(3)? as u64,
        cron_expr: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        next_fire_ms: row.get(6)?,
        template_json: row.get(7)?,
        updated_at_ms: row.get(8)?,
    })
}

fn parse_occurrence_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OccurrenceRecord> {
    let suid_s: String = row.get(0)?;
    let schedule_uid = Uuid::parse_str(&suid_s).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let run_s: Option<String> = row.get(3)?;
    let run_uid = match run_s {
        Some(s) => Some(Uuid::parse_str(&s).map_err(|_| rusqlite::Error::InvalidQuery)?),
        None => None,
    };
    let status_s: String = row.get(4)?;
    let status = OccurrenceStatus::parse(&status_s).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok(OccurrenceRecord {
        schedule_uid,
        generation: row.get::<_, i64>(1)? as u64,
        scheduled_at_ms: row.get(2)?,
        run_uid,
        status,
        reason: row.get(5)?,
        created_at_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

impl Store {
    /// Create a durable UTC schedule (generation 1) and compute its first `next_fire_ms`.
    pub fn create_schedule(
        &self,
        input: CreateSchedule,
        now_ms: i64,
    ) -> Result<ScheduleRecord, ScheduleError> {
        if input.workspace.trim().is_empty() || input.name.trim().is_empty() {
            return Err(ScheduleError::InvalidTemplate(
                "workspace and name must be non-empty".into(),
            ));
        }
        let expr = CronExpr::parse(&input.cron_expr)?;
        validate_template(&input.template_json)?;
        let next_fire_ms = if input.enabled {
            expr.next_after(now_ms)
        } else {
            None
        };
        let rec = ScheduleRecord {
            uid: input.uid,
            workspace: input.workspace,
            name: input.name,
            generation: 1,
            cron_expr: expr.as_str().to_owned(),
            enabled: input.enabled,
            next_fire_ms,
            template_json: input.template_json,
            updated_at_ms: now_ms,
        };
        let res = self.conn.execute(
            "INSERT INTO schedules (uid, workspace, name, generation, cron_expr, enabled, next_fire_ms, template_json, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rec.uid.to_string(),
                rec.workspace,
                rec.name,
                rec.generation as i64,
                rec.cron_expr,
                i64::from(rec.enabled),
                rec.next_fire_ms,
                rec.template_json,
                rec.updated_at_ms,
            ],
        );
        match res {
            Ok(_) => Ok(rec),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(ScheduleError::Conflict(
                    "schedule UID or (workspace, name) already exists".into(),
                ))
            }
            Err(e) => Err(ScheduleError::Storage(db_err(e))),
        }
    }

    /// Update cron expression and/or template: bumps `generation` for future occurrences while
    /// leaving any currently running occurrence untouched (A10 / A24).
    pub fn update_schedule(
        &self,
        uid: Uuid,
        cron_expr: &str,
        template_json: &str,
        now_ms: i64,
    ) -> Result<ScheduleRecord, ScheduleError> {
        let mut cur = self.get_schedule(uid)?.ok_or(ScheduleError::NotFound)?;
        let expr = CronExpr::parse(cron_expr)?;
        validate_template(template_json)?;
        cur.generation = cur.generation.saturating_add(1);
        cur.cron_expr = expr.as_str().to_owned();
        cur.template_json = template_json.to_owned();
        cur.next_fire_ms = if cur.enabled {
            expr.next_after(now_ms)
        } else {
            None
        };
        cur.updated_at_ms = now_ms;
        self.conn
            .execute(
                "UPDATE schedules
                 SET generation = ?2, cron_expr = ?3, next_fire_ms = ?4, template_json = ?5, updated_at_ms = ?6
                 WHERE uid = ?1",
                params![
                    uid.to_string(),
                    cur.generation as i64,
                    cur.cron_expr,
                    cur.next_fire_ms,
                    cur.template_json,
                    cur.updated_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(cur)
    }

    /// Enable or disable a schedule. Disabling stops future occurrences without cancelling or
    /// touching any already-started `Run` (A24).
    pub fn set_schedule_enabled(
        &self,
        uid: Uuid,
        enabled: bool,
        now_ms: i64,
    ) -> Result<ScheduleRecord, ScheduleError> {
        let mut cur = self.get_schedule(uid)?.ok_or(ScheduleError::NotFound)?;
        let expr = CronExpr::parse(&cur.cron_expr)?;
        cur.enabled = enabled;
        cur.next_fire_ms = if enabled {
            expr.next_after(now_ms)
        } else {
            None
        };
        cur.updated_at_ms = now_ms;
        self.conn
            .execute(
                "UPDATE schedules SET enabled = ?2, next_fire_ms = ?3, updated_at_ms = ?4 WHERE uid = ?1",
                params![
                    uid.to_string(),
                    i64::from(cur.enabled),
                    cur.next_fire_ms,
                    cur.updated_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(cur)
    }

    pub fn get_schedule(&self, uid: Uuid) -> Result<Option<ScheduleRecord>, ScheduleError> {
        self.conn
            .query_row(
                "SELECT uid, workspace, name, generation, cron_expr, enabled, next_fire_ms, template_json, updated_at_ms
                 FROM schedules WHERE uid = ?1",
                [uid.to_string()],
                parse_schedule_row,
            )
            .optional()
            .map_err(|e| ScheduleError::Storage(db_err(e)))
    }

    pub fn list_schedules(
        &self,
        workspace: Option<&str>,
    ) -> Result<Vec<ScheduleRecord>, ScheduleError> {
        let mut out = Vec::new();
        if let Some(ws) = workspace {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT uid, workspace, name, generation, cron_expr, enabled, next_fire_ms, template_json, updated_at_ms
                     FROM schedules WHERE workspace = ?1 ORDER BY uid",
                )
                .map_err(db_err)?;
            let rows = stmt.query_map([ws], parse_schedule_row).map_err(db_err)?;
            for r in rows {
                out.push(r.map_err(db_err)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT uid, workspace, name, generation, cron_expr, enabled, next_fire_ms, template_json, updated_at_ms
                     FROM schedules ORDER BY uid",
                )
                .map_err(db_err)?;
            let rows = stmt.query_map([], parse_schedule_row).map_err(db_err)?;
            for r in rows {
                out.push(r.map_err(db_err)?);
            }
        }
        Ok(out)
    }

    /// Earliest UTC `next_fire_ms` across all enabled schedules (`None` if none are active).
    pub fn earliest_schedule_wakeup_ms(&self) -> Result<Option<i64>, ScheduleError> {
        self.conn
            .query_row(
                "SELECT MIN(next_fire_ms) FROM schedules WHERE enabled = 1 AND next_fire_ms IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ScheduleError::Storage(db_err(e)))
    }

    /// Advance a schedule's `next_fire_ms` after processing due occurrences.
    pub fn advance_schedule_next_fire(
        &self,
        uid: Uuid,
        next_fire_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<(), ScheduleError> {
        self.conn
            .execute(
                "UPDATE schedules SET next_fire_ms = ?2, updated_at_ms = ?3 WHERE uid = ?1",
                params![uid.to_string(), next_fire_ms, now_ms],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_occurrence(
        &self,
        schedule_uid: Uuid,
        generation: u64,
        scheduled_at_ms: i64,
    ) -> Result<Option<OccurrenceRecord>, ScheduleError> {
        self.conn
            .query_row(
                "SELECT schedule_uid, generation, scheduled_at_ms, run_uid, status, reason, created_at_ms, updated_at_ms
                 FROM schedule_occurrences
                 WHERE schedule_uid = ?1 AND generation = ?2 AND scheduled_at_ms = ?3",
                params![schedule_uid.to_string(), generation as i64, scheduled_at_ms],
                parse_occurrence_row,
            )
            .optional()
            .map_err(|e| ScheduleError::Storage(db_err(e)))
    }

    pub fn list_occurrences(
        &self,
        schedule_uid: Uuid,
    ) -> Result<Vec<OccurrenceRecord>, ScheduleError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT schedule_uid, generation, scheduled_at_ms, run_uid, status, reason, created_at_ms, updated_at_ms
                 FROM schedule_occurrences
                 WHERE schedule_uid = ?1
                 ORDER BY scheduled_at_ms ASC, generation ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([schedule_uid.to_string()], parse_occurrence_row)
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    /// Return the active (`reserved` or `running`) occurrence for `schedule_uid`, if any.
    pub fn active_occurrence(
        &self,
        schedule_uid: Uuid,
    ) -> Result<Option<OccurrenceRecord>, ScheduleError> {
        self.conn
            .query_row(
                "SELECT schedule_uid, generation, scheduled_at_ms, run_uid, status, reason, created_at_ms, updated_at_ms
                 FROM schedule_occurrences
                 WHERE schedule_uid = ?1 AND status IN ('reserved', 'running')
                 LIMIT 1",
                [schedule_uid.to_string()],
                parse_occurrence_row,
            )
            .optional()
            .map_err(|e| ScheduleError::Storage(db_err(e)))
    }

    /// Atomically persist the unique `(schedule_uid, generation, scheduled_at_ms)` occurrence
    /// BEFORE launching a `Run` (A24). Enforces disabled check, idempotent deduplication, and
    /// single-active no-overlap protection inside one SQLite savepoint.
    pub fn reserve_occurrence(
        &self,
        schedule_uid: Uuid,
        generation: u64,
        scheduled_at_ms: i64,
        proposed_run_uid: Uuid,
        now_ms: i64,
    ) -> Result<ReserveOutcome, ScheduleError> {
        // 1. Check if this exact (schedule_uid, generation, scheduled_at_ms) already exists first.
        if let Some(existing) = self.get_occurrence(schedule_uid, generation, scheduled_at_ms)? {
            return Ok(ReserveOutcome::AlreadyRecorded { existing });
        }
        let sched = self
            .get_schedule(schedule_uid)?
            .ok_or(ScheduleError::NotFound)?;
        if !sched.enabled {
            self.record_skipped_occurrence(
                schedule_uid,
                generation,
                scheduled_at_ms,
                OccurrenceStatus::SkippedDisabled,
                "schedule disabled",
                now_ms,
            )?;
            return Ok(ReserveOutcome::Disabled);
        }
        // 2. Prevent overlap if an earlier run of this schedule is still active.
        if let Some(active) = self.active_occurrence(schedule_uid)? {
            self.record_skipped_occurrence(
                schedule_uid,
                generation,
                scheduled_at_ms,
                OccurrenceStatus::SkippedOverlap,
                &format!(
                    "previous occurrence {} still {}",
                    active.scheduled_at_ms,
                    active.status.as_str()
                ),
                now_ms,
            )?;
            return Ok(ReserveOutcome::Overlap {
                active_run_uid: active.run_uid,
            });
        }
        // 3. Persist the unique key BEFORE starting the Run.
        let inserted = self.conn.execute(
            "INSERT INTO schedule_occurrences
             (schedule_uid, generation, scheduled_at_ms, run_uid, status, reason, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'reserved', NULL, ?5, ?5)",
            params![
                schedule_uid.to_string(),
                generation as i64,
                scheduled_at_ms,
                proposed_run_uid.to_string(),
                now_ms,
            ],
        );
        match inserted {
            Ok(_) => Ok(ReserveOutcome::Reserved {
                run_uid: proposed_run_uid,
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                if let Some(existing) =
                    self.get_occurrence(schedule_uid, generation, scheduled_at_ms)?
                {
                    Ok(ReserveOutcome::AlreadyRecorded { existing })
                } else if let Some(active) = self.active_occurrence(schedule_uid)? {
                    Ok(ReserveOutcome::Overlap {
                        active_run_uid: active.run_uid,
                    })
                } else {
                    Err(ScheduleError::Conflict(
                        "occurrence constraint violation".into(),
                    ))
                }
            }
            Err(e) => Err(ScheduleError::Storage(db_err(e))),
        }
    }

    pub fn mark_occurrence_running(
        &self,
        schedule_uid: Uuid,
        generation: u64,
        scheduled_at_ms: i64,
        now_ms: i64,
    ) -> Result<(), ScheduleError> {
        self.conn
            .execute(
                "UPDATE schedule_occurrences
                 SET status = 'running', updated_at_ms = ?4
                 WHERE schedule_uid = ?1 AND generation = ?2 AND scheduled_at_ms = ?3 AND status = 'reserved'",
                params![
                    schedule_uid.to_string(),
                    generation as i64,
                    scheduled_at_ms,
                    now_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn finish_occurrence(
        &self,
        schedule_uid: Uuid,
        generation: u64,
        scheduled_at_ms: i64,
        final_status: OccurrenceStatus,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<(), ScheduleError> {
        if !matches!(
            final_status,
            OccurrenceStatus::Succeeded | OccurrenceStatus::Failed | OccurrenceStatus::Cancelled
        ) {
            return Err(ScheduleError::Conflict(format!(
                "invalid terminal occurrence status {:?}",
                final_status
            )));
        }
        self.conn
            .execute(
                "UPDATE schedule_occurrences
                 SET status = ?4, reason = ?5, updated_at_ms = ?6
                 WHERE schedule_uid = ?1 AND generation = ?2 AND scheduled_at_ms = ?3",
                params![
                    schedule_uid.to_string(),
                    generation as i64,
                    scheduled_at_ms,
                    final_status.as_str(),
                    reason,
                    now_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn record_skipped_occurrence(
        &self,
        schedule_uid: Uuid,
        generation: u64,
        scheduled_at_ms: i64,
        status: OccurrenceStatus,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), ScheduleError> {
        if !matches!(
            status,
            OccurrenceStatus::SkippedMissed
                | OccurrenceStatus::SkippedOverlap
                | OccurrenceStatus::SkippedDisabled
        ) {
            return Err(ScheduleError::Conflict(format!(
                "invalid skipped status {:?}",
                status
            )));
        }
        self.conn
            .execute(
                "INSERT OR IGNORE INTO schedule_occurrences
                 (schedule_uid, generation, scheduled_at_ms, run_uid, status, reason, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?6)",
                params![
                    schedule_uid.to_string(),
                    generation as i64,
                    scheduled_at_ms,
                    status.as_str(),
                    reason,
                    now_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }
}
