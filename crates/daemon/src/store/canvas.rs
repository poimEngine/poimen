//! A bounded change index over durable event-run members. Repeated changes to
//! the same member occupy one row. Resetting the cursor reconstructs the map.
use super::{Store, db_err};
use rusqlite::params;
use serde_json::{Value, json};
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS canvas_members (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    run_uid TEXT NOT NULL, agent_name TEXT NOT NULL,
    UNIQUE(run_uid, agent_name)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_canvas_cursor ON canvas_members(run_uid,seq);
CREATE TABLE IF NOT EXISTS canvas_attempts (
    run_uid TEXT NOT NULL, agent_name TEXT NOT NULL, pane TEXT NOT NULL,
    session TEXT NOT NULL, attempt TEXT NOT NULL PRIMARY KEY
) STRICT;
CREATE INDEX IF NOT EXISTS idx_canvas_attempt ON canvas_attempts(run_uid,agent_name);
INSERT OR IGNORE INTO canvas_attempts
SELECT a.run_uid,a.agent_name,p.pane,p.session,p.attempt FROM event_pattern_agents a
JOIN agent_policies p ON p.session=a.session_id AND p.pane=a.pane_id;
CREATE TRIGGER IF NOT EXISTS canvas_attempt_on_member AFTER INSERT ON event_pattern_agents
BEGIN
    INSERT OR IGNORE INTO canvas_attempts
    SELECT NEW.run_uid,NEW.agent_name,p.pane,p.session,p.attempt FROM agent_policies p
    WHERE p.session=NEW.session_id AND p.pane=NEW.pane_id;
END;
CREATE TRIGGER IF NOT EXISTS canvas_attempt_on_policy AFTER INSERT ON agent_policies
BEGIN
    INSERT OR IGNORE INTO canvas_attempts
    SELECT a.run_uid,a.agent_name,NEW.pane,NEW.session,NEW.attempt FROM event_pattern_agents a
    WHERE a.session_id=NEW.session AND a.pane_id=NEW.pane;
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms
    WHERE session_id=NEW.session AND pane_id=NEW.pane;
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_on_attempt AFTER INSERT ON thread_attempts
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms WHERE session_id=NEW.session_id;
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_attempt_ended AFTER UPDATE OF ended ON thread_attempts
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms WHERE session_id=NEW.session_id;
END;
CREATE TRIGGER IF NOT EXISTS canvas_member_added AFTER INSERT ON event_pattern_agents
BEGIN
    INSERT OR REPLACE INTO canvas_members(run_uid,agent_name) VALUES(NEW.run_uid,NEW.agent_name);
END;
CREATE TRIGGER IF NOT EXISTS canvas_member_updated AFTER UPDATE ON event_pattern_agents
BEGIN
    DELETE FROM canvas_members WHERE run_uid=NEW.run_uid AND agent_name=NEW.agent_name;
    INSERT INTO canvas_members(run_uid,agent_name) VALUES(NEW.run_uid,NEW.agent_name);
END;
CREATE INDEX IF NOT EXISTS idx_ticket_canvas_member ON flow_tickets(run_uid,agent_name);
CREATE INDEX IF NOT EXISTS idx_canvas_thread_session ON thread_attempts(session_id);
CREATE TRIGGER IF NOT EXISTS canvas_new_ticket AFTER INSERT ON flow_tickets
BEGIN
    DELETE FROM canvas_members WHERE run_uid=NEW.run_uid AND agent_name=NEW.agent_name;
    INSERT INTO canvas_members(run_uid,agent_name) VALUES(NEW.run_uid,NEW.agent_name);
END;
CREATE TRIGGER IF NOT EXISTS canvas_changed_ticket AFTER UPDATE OF state,reason ON flow_tickets
BEGIN
    DELETE FROM canvas_members WHERE run_uid=NEW.run_uid AND agent_name=NEW.agent_name;
    INSERT INTO canvas_members(run_uid,agent_name) VALUES(NEW.run_uid,NEW.agent_name);
END;
CREATE TRIGGER IF NOT EXISTS canvas_completed_ticket AFTER INSERT ON flow_completions
BEGIN
    UPDATE flow_tickets SET state=state WHERE attempt_uid=NEW.attempt_uid;
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_requests_INSERT AFTER INSERT ON thread_requests
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms
    WHERE session_id IN (SELECT session_id FROM thread_attempts WHERE thread_uid=NEW.thread_uid AND ended=0);
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_requests_UPDATE AFTER UPDATE OF state ON thread_requests
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms
    WHERE session_id IN (SELECT session_id FROM thread_attempts WHERE thread_uid=NEW.thread_uid AND ended=0);
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_limits_INSERT AFTER INSERT ON thread_limits
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms
    WHERE session_id IN (SELECT session_id FROM thread_attempts WHERE thread_uid=NEW.thread_uid AND ended=0);
END;
CREATE TRIGGER IF NOT EXISTS canvas_thread_limits_UPDATE AFTER UPDATE OF state ON thread_limits
BEGIN
    UPDATE event_pattern_agents SET updated_at_ms=updated_at_ms
    WHERE session_id IN (SELECT session_id FROM thread_attempts WHERE thread_uid=NEW.thread_uid AND ended=0);
END;
INSERT OR IGNORE INTO canvas_members(run_uid,agent_name)
SELECT run_uid,agent_name FROM flow_tickets;
INSERT INTO canvas_members(run_uid,agent_name)
SELECT a.run_uid,a.agent_name FROM event_pattern_agents a WHERE NOT EXISTS
 (SELECT 1 FROM canvas_members c WHERE c.run_uid=a.run_uid AND c.agent_name=a.agent_name);
"#;

impl Store {
    pub(crate) fn canvas_members(&self, run: Uuid, after: i64) -> io::Result<(i64, Vec<Value>)> {
        let mut stmt = self.conn.prepare(
            "SELECT c.seq,c.agent_name,coalesce(a.node_id,f.node_id),a.role,a.session_id,a.pane_id,
                    coalesce(a.replica_index,f.replica_index),
                    coalesce(substr(a.blocked_reason,1,256),
                      (SELECT CASE WHEN json_extract(q.ask,'$.kind')='permission' THEN 'Permission decision' ELSE 'Assistant request pending' END
                       FROM thread_requests q WHERE q.thread_uid=t.thread_uid AND q.state='pending' AND t.ended=0 LIMIT 1),
                      (SELECT 'Provider limit' || coalesce(' until ' || l.resets_at_ms || ' ms UTC','')
                       FROM thread_limits l WHERE l.thread_uid=t.thread_uid AND t.ended=0 AND l.state IN ('waiting','scheduled')),
                      substr(f.reason,1,256)),
                    coalesce((SELECT p.attempt FROM canvas_attempts p
                     WHERE p.run_uid=c.run_uid AND p.agent_name=c.agent_name AND p.session=a.session_id
                     ORDER BY p.rowid DESC LIMIT 1), f.attempt_uid),a.consumer_group,t.thread_uid,
                     CASE WHEN done.attempt_uid IS NOT NULL THEN 'done' ELSE f.state END
             FROM canvas_members c LEFT JOIN event_pattern_agents a USING(run_uid,agent_name)
             LEFT JOIN flow_tickets f ON f.run_uid=c.run_uid AND f.agent_name=c.agent_name
             LEFT JOIN flow_completions done ON done.attempt_uid=f.attempt_uid
             LEFT JOIN thread_attempts t ON t.uid=(SELECT h.uid FROM thread_attempts h WHERE h.session_id=a.session_id ORDER BY h.rowid DESC LIMIT 1)
             WHERE c.run_uid=?1 AND c.seq>?2 ORDER BY c.seq LIMIT 12"
        ).map_err(db_err)?;
        let mut cursor = after;
        let rows = stmt.query_map(params![run.to_string(), after], |r| {
            cursor = r.get(0)?;
            Ok(json!({"agent_name":r.get::<_,String>(1)?, "node_id":r.get::<_,String>(2)?,
                "role":r.get::<_,Option<String>>(3)?, "session":r.get::<_,Option<String>>(4)?,
                "pane":r.get::<_,Option<String>>(5)?, "replica_index":r.get::<_,i64>(6)?,
                "blocked_reason":r.get::<_,Option<String>>(7)?, "attempt":r.get::<_,Option<String>>(8)?,
                "consumer_group":r.get::<_,Option<String>>(9)?, "thread":r.get::<_,Option<String>>(10)?, "state":r.get::<_,Option<String>>(11)?}))
        }).map_err(db_err)?.collect::<Result<Vec<_>,_>>().map_err(db_err)?;
        Ok((cursor, rows))
    }
}

impl Store {
    pub(crate) fn canvas_evidence(&self, run: Uuid, agent: &str) -> io::Result<Value> {
        let mut stmt = self.conn.prepare(
            "SELECT d.message_id,e.sha256,e.attempt_uid,e.input_revision,e.format,substr(d.payload,1,512)
             FROM canvas_attempts p
             JOIN agent_evidence e ON e.producer=p.pane AND e.attempt_uid=p.attempt
             JOIN agent_deliveries d USING(producer,recipient,result_key)
             WHERE p.run_uid=?1 AND p.agent_name=?2 AND e.accepted_at_ms IS NOT NULL
             ORDER BY e.accepted_at_ms DESC LIMIT 8"
        ).map_err(db_err)?;
        let rows = stmt
            .query_map(params![run.to_string(), agent], |r| {
                Ok(json!({
                    "message":r.get::<_,String>(0)?, "sha256":r.get::<_,String>(1)?,
                    "attempt":r.get::<_,String>(2)?, "revision":r.get::<_,String>(3)?,
                    "format":r.get::<_,String>(4)?, "preview":r.get::<_,String>(5)?
                }))
            })
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(json!({"run_uid":run,"agent_name":agent,"evidence":rows}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_reports_admission_permission_and_provider_waits_as_they_change() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        Store::initialize(&conn).unwrap();
        let db = Store {
            conn,
            mailbox_writes: Default::default(),
            _writer: std::fs::File::open(".").unwrap(),
        };
        let run = Uuid::now_v7();
        db.create_event_run(run, "w1", "review", "{}", "fixture", ".", None, 1)
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO flow_schedules VALUES(?1,1,NULL,'hash',2,1)",
                [run.to_string()],
            )
            .unwrap();
        db.conn.execute("INSERT INTO flow_tickets (attempt_uid,run_uid,node_id,replica_index,agent_name,starter,state,reason)
            VALUES('attempt',?1,'review',0,'review',1,'ready','waiting for 64 MiB')",[run.to_string()]).unwrap();
        let mut cursor = 0;
        let mut read = || {
            let (next, mut rows) = db.canvas_members(run, cursor).unwrap();
            assert!(next > cursor);
            cursor = next;
            assert_eq!(rows.len(), 1);
            rows.pop().unwrap()
        };
        let ticket = read();
        assert_eq!(ticket["blocked_reason"], "waiting for 64 MiB");
        assert_eq!(ticket["state"], "ready");
        assert!(ticket["session"].is_null());
        db.conn
            .execute("UPDATE flow_tickets SET state='started',reason=NULL", [])
            .unwrap();
        db.conn.execute("INSERT INTO event_pattern_agents
            (run_uid,node_id,replica_index,agent_name,role,pane_id,session_id,is_starter,consumer_group,consumes_json,publishes_json,updated_at_ms)
            VALUES(?,'review',0,'review','reviewer','w1:p1','s1',1,'review','[]','[]',1)",[run.to_string()]).unwrap();
        db.conn.execute_batch(r#"
            INSERT INTO threads VALUES('thread','review',X'2e',0,0,0);
            INSERT INTO thread_attempts VALUES('attempt','thread','s1',NULL,0,0);
            INSERT INTO thread_limits VALUES('thread','turn',123,0,NULL,'waiting');
            INSERT INTO thread_requests VALUES(NULL,'request','thread','turn','item','{"kind":"permission"}',0,NULL,'pending');
        "#).unwrap();
        let active = read();
        assert_eq!(active["blocked_reason"], "Permission decision");
        assert_eq!(active["thread"], "thread");
        db.conn
            .execute("UPDATE thread_requests SET state='answered'", [])
            .unwrap();
        assert_eq!(read()["blocked_reason"], "Provider limit until 123 ms UTC");
        db.conn
            .execute("UPDATE thread_attempts SET ended=1", [])
            .unwrap();
        assert!(read()["blocked_reason"].is_null());
        db.conn
            .execute(
                "INSERT INTO flow_completions VALUES('attempt','done',123)",
                [],
            )
            .unwrap();
        assert_eq!(read()["state"], "done");
        assert!(db.canvas_members(run, cursor).unwrap().1.is_empty());
    }
}
