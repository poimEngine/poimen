//! Origin queue. The daemon's private writer lock fences controller restarts.
//! Only this table contains the prompt. It never enters the public resource journal.
use super::{OptionalExtension, Store, db_err, params};
use poimen_protocol::capacity::{CapacityTask, TaskSpec, TaskState};
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = "
CREATE INDEX IF NOT EXISTS active_attempts_by_origin ON remote_attempts(origin)
    WHERE phase NOT IN ('finished','failed_before_start');
CREATE INDEX IF NOT EXISTS pending_capacity ON remote_reservations(attempt_uid) WHERE phase='held';
CREATE TABLE IF NOT EXISTS capacity_tasks(
    id TEXT PRIMARY KEY, workspace TEXT NOT NULL, policy TEXT NOT NULL,
    created INTEGER NOT NULL, priority INTEGER NOT NULL,
    due INTEGER, active INTEGER NOT NULL, revision INTEGER NOT NULL, body TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS capacity_due ON capacity_tasks(due) WHERE due IS NOT NULL;
CREATE TABLE IF NOT EXISTS pressure_latches(policy TEXT PRIMARY KEY, high INTEGER NOT NULL) STRICT;
";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Job {
    pub task: CapacityTask,
    pub spec: TaskSpec,
    pub revision: u64,
    pub failures: u8,
    pub cancel: bool,
    pub after_stop: Option<TaskState>,
    pub deadline_ms: Option<i64>,
}

fn encode(job: &Job) -> io::Result<String> {
    serde_json::to_string(job).map_err(io::Error::other)
}

impl Store {
    pub(crate) fn capacity_job(
        &self,
        id: Uuid,
        workspace: Option<&str>,
    ) -> io::Result<Option<Job>> {
        let body: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM capacity_tasks WHERE id=?1 AND (?2 IS NULL OR workspace=?2)",
                params![id.to_string(), workspace],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        body.map(|s| serde_json::from_str(&s).map_err(io::Error::other))
            .transpose()
    }

    pub(crate) fn submit_capacity(&self, job: &Job) -> io::Result<Job> {
        let t = &job.task;
        if let Some(existing) = self.capacity_job(t.request_id, None)? {
            if existing.task.workspace != t.workspace || existing.spec != job.spec {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "request identity conflict",
                ));
            }
            return Ok(existing);
        }
        let count: u32 = self
            .conn
            .query_row(
                "SELECT count(*) FROM capacity_tasks WHERE due IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if count >= 256 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "pending capacity queue is full",
            ));
        }
        self.conn
            .execute(
                "INSERT INTO capacity_tasks VALUES (?1,?2,?3,?4,?5,0,0,0,?6)",
                params![
                    t.request_id.to_string(),
                    t.workspace,
                    job.spec.policy,
                    t.created_ms,
                    t.priority,
                    encode(job)?
                ],
            )
            .map_err(db_err)?;
        Ok(job.clone())
    }

    /// The controller never overwrites a cancellation that raced a network round trip.
    pub(crate) fn save_capacity(&self, job: &mut Job, due: i64) -> io::Result<()> {
        let revision = job.revision;
        job.revision += 1;
        let done = matches!(
            job.task.state,
            TaskState::Finished | TaskState::Cancelled | TaskState::Denied
        );
        let changed=self.conn.execute("UPDATE capacity_tasks SET body=?1, revision=revision+1, due=?2, active=?3 WHERE id=?4 AND revision=?5",
            params![encode(job)?,(!done).then_some(due),!done && job.task.launch.is_some(),job.task.request_id.to_string(),revision]).map_err(db_err)?;
        if changed != 1 {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "task changed"));
        }
        Ok(())
    }

    pub(crate) fn due_capacity(&self, now: i64) -> io::Result<Vec<Uuid>> {
        // A minute of waiting earns one priority level. At the cap, oldest wins.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id FROM capacity_tasks WHERE due<=?1
            ORDER BY active DESC, min(9, priority+max(0,?1-created)/60000) DESC, created, id",
            )
            .map_err(db_err)?;
        stmt.query_map([now], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .map(|id| id.map_err(db_err)?.parse().map_err(io::Error::other))
            .collect()
    }

    pub(crate) fn active_capacity(&self, policy: &str, exclude: Uuid) -> io::Result<u32> {
        self.conn
            .query_row(
                "SELECT count(*) FROM capacity_tasks WHERE policy=?1 AND active=1 AND id<>?2",
                params![policy, exclude.to_string()],
                |r| r.get(0),
            )
            .map_err(db_err)
    }

    pub(crate) fn pressure(
        &self,
        policy: &str,
        total: u64,
        available: u64,
        p: poimen_config::PressurePolicy,
    ) -> io::Result<Option<bool>> {
        let old = self
            .conn
            .query_row(
                "SELECT high FROM pressure_latches WHERE policy=?1",
                [policy],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        let high = poimen_domain::placement::memory_pressure(
            total,
            available,
            p.high_percent,
            p.recovery_percent,
            old.unwrap_or(false),
        );
        if let Some(high) = high
            && Some(high) != old
        {
            self.conn
                .execute(
                    "INSERT OR REPLACE INTO pressure_latches VALUES(?1,?2)",
                    params![policy, high],
                )
                .map_err(db_err)?;
        }
        Ok(high)
    }

    /// Wake all waiting tasks after a measured release. Coalesce a burst by
    /// changing only rows not already due. Running tasks stay on their owner.
    pub(crate) fn capacity_released(&self) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE capacity_tasks SET due=0 WHERE active=0 AND due>0",
                [],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// The destination may have crashed after Prepared. A claim is never
    /// allowed to expire a committed spawn intent or a running holder.
    pub(crate) fn expire_preparations(&self, now: i64) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let n = tx
            .execute(
                "UPDATE remote_attempts SET phase='failed_before_start'
            WHERE phase='claiming' AND attempt_uid IN
            (SELECT attempt_uid FROM remote_reservations WHERE phase='held' AND expires_at_ms<?1)",
                [now],
            )
            .map_err(db_err)?;
        if n > 0 {
            tx.execute("UPDATE remote_reservations SET phase='released'
                WHERE phase='held' AND EXISTS (SELECT 1 FROM remote_attempts a
                WHERE a.attempt_uid=remote_reservations.attempt_uid AND a.phase='failed_before_start')",[]).map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    /// Held attempts are not yet in the registry. Consumed ones are charged by survey().
    pub(crate) fn held_capacity(&self, now: i64) -> io::Result<u64> {
        self.conn
            .query_row(
                "SELECT coalesce(sum(r.bytes),0) FROM remote_reservations r
            JOIN remote_attempts a USING(attempt_uid)
            WHERE r.phase='held' AND (a.phase!='claiming' OR r.expires_at_ms>=?1)",
                [now],
                |r| r.get(0),
            )
            .map_err(db_err)
    }
}
