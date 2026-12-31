//! Durable SQLite storage for Flow v2 event-driven pattern runs and their agents (#554).

use super::{Store, db_err};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS event_pattern_runs (
    run_uid TEXT PRIMARY KEY,
    workspace TEXT NOT NULL,
    pattern_name TEXT NOT NULL,
    flow_json TEXT NOT NULL,
    goal TEXT NOT NULL,
    cwd TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT,
    task_uid TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
) STRICT;

CREATE TABLE IF NOT EXISTS flow_topic_retention (
    run_uid TEXT PRIMARY KEY REFERENCES event_pattern_runs(run_uid),
    ttl_ms INTEGER NOT NULL CHECK(ttl_ms > 0),
    collect_after_ms INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS idx_flow_topic_collection ON flow_topic_retention(collect_after_ms) WHERE collect_after_ms IS NOT NULL;

CREATE TRIGGER IF NOT EXISTS schedule_topic_collection AFTER UPDATE OF state ON event_pattern_runs
WHEN NEW.state <> OLD.state
BEGIN
    UPDATE flow_topic_retention SET collect_after_ms = CASE
        WHEN NEW.state IN ('done','failed','stopped') THEN NEW.finished_at_ms + ttl_ms
        ELSE NULL END WHERE run_uid = NEW.run_uid;
END;

CREATE TABLE IF NOT EXISTS event_pattern_bindings (
    run_uid TEXT PRIMARY KEY REFERENCES event_pattern_runs(run_uid) ON DELETE CASCADE,
    review_json TEXT NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_event_runs_ws ON event_pattern_runs(workspace, created_at_ms);

CREATE TABLE IF NOT EXISTS event_pattern_agents (
    run_uid TEXT NOT NULL,
    node_id TEXT NOT NULL,
    replica_index INTEGER NOT NULL,
    agent_name TEXT NOT NULL,
    role TEXT NOT NULL,
    pane_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    is_starter INTEGER NOT NULL,
    consumer_group TEXT NOT NULL,
    persona TEXT,
    consumes_json TEXT NOT NULL,
    publishes_json TEXT NOT NULL,
    blocked_reason TEXT,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (run_uid, agent_name)
) STRICT;

CREATE INDEX IF NOT EXISTS idx_event_agents_pane ON event_pattern_agents(pane_id);
CREATE INDEX IF NOT EXISTS idx_event_agents_session ON event_pattern_agents(session_id);
"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventRunState {
    Starting,
    Running,
    Paused,
    Done,
    Degraded,
    Failed,
    Stalled,
    Stopped,
}

impl EventRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Stalled => "stalled",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "starting" => Some(Self::Starting),
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "done" => Some(Self::Done),
            "degraded" => Some(Self::Degraded),
            "failed" => Some(Self::Failed),
            "stalled" => Some(Self::Stalled),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }

    pub fn suppresses_wake(self) -> bool {
        matches!(
            self,
            Self::Paused | Self::Done | Self::Failed | Self::Stopped
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventRunRecord {
    pub run_uid: Uuid,
    pub workspace: String,
    pub pattern_name: String,
    #[serde(skip_serializing)]
    pub flow_json: String,
    pub goal: String,
    pub cwd: String,
    pub state: EventRunState,
    pub reason: Option<String>,
    pub task_uid: Option<Uuid>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventAgentRecord {
    pub run_uid: Uuid,
    pub node_id: String,
    pub replica_index: u32,
    pub agent_name: String,
    pub role: String,
    pub pane_id: String,
    pub session_id: String,
    pub is_starter: bool,
    pub consumer_group: String,
    pub persona: Option<String>,
    pub consumes: Vec<String>,
    pub publishes: Vec<String>,
    pub blocked_reason: Option<String>,
    pub updated_at_ms: i64,
}

fn parse_run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRunRecord> {
    let uid_raw: String = row.get(0)?;
    let run_uid = Uuid::parse_str(&uid_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let state_raw: String = row.get(6)?;
    let state = EventRunState::parse(&state_raw).unwrap_or(EventRunState::Failed);
    let task_raw: Option<String> = row.get(8)?;
    let task_uid = task_raw.and_then(|s| Uuid::parse_str(&s).ok());
    Ok(EventRunRecord {
        run_uid,
        workspace: row.get(1)?,
        pattern_name: row.get(2)?,
        flow_json: row.get(3)?,
        goal: row.get(4)?,
        cwd: row.get(5)?,
        state,
        reason: row.get(7)?,
        task_uid,
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
    })
}

fn parse_agent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventAgentRecord> {
    let uid_raw: String = row.get(0)?;
    let run_uid = Uuid::parse_str(&uid_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let consumes_raw: String = row.get(10)?;
    let publishes_raw: String = row.get(11)?;
    let consumes: Vec<String> = serde_json::from_str(&consumes_raw).unwrap_or_default();
    let publishes: Vec<String> = serde_json::from_str(&publishes_raw).unwrap_or_default();
    Ok(EventAgentRecord {
        run_uid,
        node_id: row.get(1)?,
        replica_index: row.get::<_, i64>(2)? as u32,
        agent_name: row.get(3)?,
        role: row.get(4)?,
        pane_id: row.get(5)?,
        session_id: row.get(6)?,
        is_starter: row.get::<_, i64>(7)? != 0,
        consumer_group: row.get(8)?,
        persona: row.get(9)?,
        consumes,
        publishes,
        blocked_reason: row.get(12)?,
        updated_at_ms: row.get(13)?,
    })
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub fn create_event_run(
        &self,
        run_uid: Uuid,
        workspace: &str,
        pattern_name: &str,
        flow_json: &str,
        goal: &str,
        cwd: &str,
        task_uid: Option<Uuid>,
        now_ms: i64,
    ) -> Result<EventRunRecord, io::Error> {
        self.conn
            .execute(
                "INSERT INTO event_pattern_runs
                 (run_uid, workspace, pattern_name, flow_json, goal, cwd, state, reason, task_uid, created_at_ms, updated_at_ms, finished_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?9, NULL)",
                params![
                    run_uid.to_string(),
                    workspace,
                    pattern_name,
                    flow_json,
                    goal,
                    cwd,
                    EventRunState::Starting.as_str(),
                    task_uid.map(|u| u.to_string()),
                    now_ms,
                ],
            )
            .map_err(db_err)?;
        self.get_event_run(run_uid)?
            .ok_or_else(|| io::Error::other("inserted event run missing"))
    }

    pub(crate) fn set_run_topic_lifetime(&self, run: Uuid, seconds: u64) -> io::Result<()> {
        let millis = i64::try_from(seconds)
            .ok()
            .and_then(|s| s.checked_mul(1000))
            .filter(|n| *n > 0)
            .ok_or_else(|| io::Error::other("invalid topic lifetime"))?;
        self.conn
            .execute(
                "INSERT INTO flow_topic_retention(run_uid,ttl_ms) VALUES(?1,?2)",
                params![run.to_string(), millis],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn collect_expired_run_messages(&self, now_ms: i64) -> io::Result<usize> {
        self.event_transaction(|| {
            let run: Option<String> = self.conn.query_row(
                "SELECT p.run_uid FROM flow_topic_retention p JOIN event_pattern_runs r USING(run_uid)
                 WHERE p.collect_after_ms <= ?1 AND r.state IN ('done','failed','stopped')
                 ORDER BY p.collect_after_ms, p.run_uid LIMIT 1",
                [now_ms], |r| r.get(0)).optional().map_err(db_err)?;
            let Some(run) = run else {return Ok(0)};
            let count = self.conn.execute(
                "DELETE FROM bus_partition_messages WHERE rowid IN (
                    SELECT m.rowid FROM bus_topics t JOIN bus_partition_messages m ON m.topic=t.topic
                    WHERE t.run_uid=?1 AND NOT EXISTS (
                        SELECT 1 FROM bus_group_leases l WHERE l.topic=m.topic AND l.partition=m.partition AND l.committed_offset < m.offset
                    ) LIMIT 128
                 )", [&run]).map_err(db_err)?;
            if count < 128 {
                let remains: bool = self.conn.query_row("SELECT EXISTS(SELECT 1 FROM bus_topics t JOIN bus_partition_messages m ON m.topic=t.topic WHERE t.run_uid=?1)", [&run], |r|r.get(0)).map_err(db_err)?;
                if remains {
                    self.conn.execute("UPDATE flow_topic_retention SET collect_after_ms=?2 WHERE run_uid=?1",params![run,now_ms.saturating_add(60_000)]).map_err(db_err)?;
                } else {
                    self.conn.execute("DELETE FROM flow_topic_retention WHERE run_uid=?1",[run]).map_err(db_err)?;
                }
            }
            Ok(count)
        })
    }

    /// Membership is tied to the policy's current session, never to a caller-supplied run ID.
    pub(crate) fn is_bound_pane(&self, pane: poimen_domain::topology::PaneId) -> io::Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_policies p
             JOIN event_pattern_agents a ON a.pane_id=p.pane AND a.session_id=p.session
             JOIN event_pattern_bindings b ON b.run_uid=a.run_uid WHERE p.pane=?1)",
                [pane.to_string()],
                |row| row.get(0),
            )
            .map_err(db_err)
    }

    pub(crate) fn pin_event_bindings(&self, run: Uuid, review: &str) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO event_pattern_bindings(run_uid, review_json) VALUES (?1, ?2)",
                params![run.to_string(), review],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn event_bindings(&self, run: Uuid) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT review_json FROM event_pattern_bindings WHERE run_uid=?1",
                params![run.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    pub fn register_event_agent(&self, agent: &EventAgentRecord) -> Result<(), io::Error> {
        let consumes_json = serde_json::to_string(&agent.consumes).unwrap_or_else(|_| "[]".into());
        let publishes_json =
            serde_json::to_string(&agent.publishes).unwrap_or_else(|_| "[]".into());
        self.conn
            .execute(
                "INSERT INTO event_pattern_agents
                 (run_uid, node_id, replica_index, agent_name, role, pane_id, session_id, is_starter, consumer_group, persona, consumes_json, publishes_json, blocked_reason, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    agent.run_uid.to_string(),
                    agent.node_id,
                    i64::from(agent.replica_index),
                    agent.agent_name,
                    agent.role,
                    agent.pane_id,
                    agent.session_id,
                    i64::from(agent.is_starter),
                    agent.consumer_group,
                    agent.persona,
                    consumes_json,
                    publishes_json,
                    agent.blocked_reason,
                    agent.updated_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_event_run(&self, run_uid: Uuid) -> Result<Option<EventRunRecord>, io::Error> {
        self.conn
            .query_row(
                "SELECT run_uid, workspace, pattern_name, flow_json, goal, cwd, state, reason, task_uid, created_at_ms, updated_at_ms, finished_at_ms
                 FROM event_pattern_runs WHERE run_uid = ?1",
                [run_uid.to_string()],
                parse_run_row,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn list_event_runs(
        &self,
        workspace: Option<&str>,
    ) -> Result<Vec<EventRunRecord>, io::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT run_uid, workspace, pattern_name, flow_json, goal, cwd, state, reason, task_uid, created_at_ms, updated_at_ms, finished_at_ms
             FROM event_pattern_runs WHERE (?1 IS NULL OR workspace = ?1) ORDER BY created_at_ms DESC LIMIT 100"
        ).map_err(db_err)?;
        stmt.query_map([workspace], parse_run_row)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)
    }

    pub fn list_event_run_agents(&self, run_uid: Uuid) -> Result<Vec<EventAgentRecord>, io::Error> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT run_uid, node_id, replica_index, agent_name, role, pane_id, session_id, is_starter, consumer_group, persona, consumes_json, publishes_json, blocked_reason, updated_at_ms
                 FROM event_pattern_agents WHERE run_uid = ?1 ORDER BY node_id ASC, replica_index ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([run_uid.to_string()], parse_agent_row)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn find_event_agent_by_pane(
        &self,
        pane_id: &str,
        attempt: Uuid,
    ) -> Result<Option<EventAgentRecord>, io::Error> {
        self.conn
            .query_row(
                "SELECT run_uid, node_id, replica_index, agent_name, role, pane_id, session_id, is_starter, consumer_group, persona, consumes_json, publishes_json, blocked_reason, updated_at_ms
                 FROM event_pattern_agents WHERE pane_id = ?1 AND session_id = (SELECT session FROM agent_policies WHERE pane=?1 AND attempt=?2)",
                params![pane_id, attempt.to_string()],
                parse_agent_row,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn set_event_run_state(
        &self,
        run_uid: Uuid,
        state: EventRunState,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<(), io::Error> {
        let finished = state.is_terminal().then_some(now_ms);
        self.conn
            .execute(
                "UPDATE event_pattern_runs
                 SET state = ?2, reason = ?3, updated_at_ms = ?4,
                     finished_at_ms = COALESCE(?5, finished_at_ms)
                 WHERE run_uid = ?1",
                params![
                    run_uid.to_string(),
                    state.as_str(),
                    reason,
                    now_ms,
                    finished
                ],
            )
            .map_err(db_err)?;
        if let Some(task_uid) = self.get_event_run(run_uid)?.and_then(|r| r.task_uid) {
            self.sync_task_from_event_run(task_uid, state, reason, now_ms)?;
        }
        Ok(())
    }

    pub fn set_event_agent_blocked(
        &self,
        run_uid: Uuid,
        pane_id: &str,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<(), io::Error> {
        self.conn
            .execute(
                "UPDATE event_pattern_agents
                 SET blocked_reason = ?3, updated_at_ms = ?4
                 WHERE run_uid = ?1 AND pane_id = ?2",
                params![run_uid.to_string(), pane_id, reason, now_ms],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn clear_event_run_blocks(&self, run_uid: Uuid, now_ms: i64) -> Result<(), io::Error> {
        self.conn
            .execute(
                "UPDATE event_pattern_agents
                 SET blocked_reason = NULL, updated_at_ms = ?2
                 WHERE run_uid = ?1",
                params![run_uid.to_string(), now_ms],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn event_transaction<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let result = f()?;
        tx.commit().map_err(db_err)?;
        Ok(result)
    }

    pub(crate) fn active_event_runs(&self) -> io::Result<Vec<EventRunRecord>> {
        let mut stmt=self.conn.prepare("SELECT run_uid, workspace, pattern_name, flow_json, goal, cwd, state, reason, task_uid, created_at_ms, updated_at_ms, finished_at_ms
            FROM event_pattern_runs WHERE state IN ('running','degraded','stalled')").map_err(db_err)?;
        stmt.query_map([], parse_run_row)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)
    }
    pub(crate) fn interrupted_event_runs(&self) -> io::Result<Vec<Uuid>> {
        let mut stmt = self
            .conn
            .prepare("SELECT run_uid FROM event_pattern_runs WHERE state='starting'")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        rows.map(|row| row.map_err(db_err)?.parse().map_err(io::Error::other))
            .collect()
    }

    /// Sessions belonging to terminal event pattern runs (`done`, `failed`, `stopped`).
    /// Idle agents from finished runs still count toward memory accounting, but do not
    /// consume active `max_concurrent` slots (#554).
    pub(crate) fn terminal_event_run_sessions(
        &self,
    ) -> io::Result<std::collections::BTreeSet<poimen_domain::session::SessionId>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT a.session_id
                 FROM event_pattern_agents a
                 JOIN event_pattern_runs r ON r.run_uid = a.run_uid
                 WHERE r.state IN ('done', 'failed', 'stopped')",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut ids = std::collections::BTreeSet::new();
        for row in rows {
            let raw = row.map_err(db_err)?;
            if let Ok(id) = raw.parse() {
                ids.insert(id);
            }
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn expiry_only_collects_finished_run_messages_after_all_consumers_release_them() {
        let dir = std::env::temp_dir().join(format!("ttl-{}", Uuid::now_v7()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let run = Uuid::now_v7();
        let db = Store::open(&dir).unwrap();
        db.create_event_run(run, "w1", "ttl", "{}", "goal", "/tmp", None, 0)
            .unwrap();
        db.set_run_topic_lifetime(run, 1).unwrap();
        for name in ["consumed", "pending"] {
            db.create_scoped_bus_topic(name, "w1", Some(run), "lead", 1, None, false, 1)
                .unwrap();
            db.publish_scoped_message(
                name,
                "w1",
                Some(run),
                "lead",
                Uuid::now_v7(),
                None,
                "data",
                2,
            )
            .unwrap();
        }
        db.subscribe_group_member("pending", "w1", Some(run), "reader", Some("review"), 3)
            .unwrap();
        assert_eq!(db.collect_expired_run_messages(5000).unwrap(), 0);
        db.set_event_run_state(run, EventRunState::Stopped, None, 10)
            .unwrap();
        assert_eq!(db.collect_expired_run_messages(1009).unwrap(), 0);
        drop(db);
        let db = Store::open(&dir).unwrap();
        assert_eq!(db.collect_expired_run_messages(1010).unwrap(), 1);
        assert_eq!(db.collect_expired_run_messages(120000).unwrap(), 0);
        let pending: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM bus_partition_messages", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pending, 1);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn run_isolation_journal_and_limit_state() {
        let dir = std::env::temp_dir().join(format!("ev-{}", Uuid::now_v7()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mut db = Store::open(&dir).unwrap();
        let id = Uuid::now_v7();
        let other = Uuid::now_v7();
        let topic = "work";
        let ws = "w1";
        for uid in [id, other] {
            db.create_event_run(uid, ws, "test", "{}", "goal", "/tmp", None, 0)
                .unwrap();
            db.create_scoped_bus_topic(topic, ws, Some(uid), "lead", 1, Some(1), false, 1)
                .unwrap();
            db.set_event_run_state(uid, EventRunState::Running, None, 1)
                .unwrap();
        }
        let msg = Uuid::now_v7();
        let send = |db: &Store, uid, mid| {
            db.publish_scoped_message(topic, ws, Some(uid), "agent", mid, None, "hello", 2)
        };
        send(&db, id, msg).unwrap();
        assert!(send(&db, other, msg).is_err());
        assert!(send(&db, id, msg).unwrap().deduplicated);
        assert!(send(&db, id, Uuid::now_v7()).is_err());
        db.rebuild_projection().unwrap();
        assert_eq!(
            db.get_event_run(id).unwrap().unwrap().state,
            EventRunState::Stalled
        );
        assert_eq!(
            db.get_event_run(other).unwrap().unwrap().state,
            EventRunState::Running
        );
        db.set_event_run_state(other, EventRunState::Stopped, None, 4)
            .unwrap();
        assert!(send(&db, other, Uuid::now_v7()).is_err());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
