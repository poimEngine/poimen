//! Durable admission tickets for opted-in event runs. Holders and bus assignments retain their
//! existing identities. A dormant ticket owns neither a PTY nor a memory reservation.
use super::{Store, db_err};
use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = include_str!("flow_tickets.sql");

#[derive(Debug, Serialize)]
pub(crate) struct FlowTicket {
    pub attempt_uid: Uuid,
    pub run_uid: Uuid,
    pub node_id: String,
    pub replica_index: u32,
    pub agent_name: String,
    pub state: String,
    pub ready_at_ms: Option<i64>,
    pub reason: Option<String>,
}

fn uid(row: &Row<'_>, i: usize) -> rusqlite::Result<Uuid> {
    row.get::<_, String>(i)?.parse().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn ticket(row: &Row<'_>) -> rusqlite::Result<FlowTicket> {
    Ok(FlowTicket {
        attempt_uid: uid(row, 0)?,
        run_uid: uid(row, 1)?,
        node_id: row.get(2)?,
        replica_index: row.get(3)?,
        agent_name: row.get(4)?,
        state: row.get(5)?,
        ready_at_ms: row.get(6)?,
        reason: row.get(7)?,
    })
}

pub(crate) struct Schedule {
    pub no_worktree: bool,
    pub command: Option<String>,
    pub plan_hash: String,
    pub max_ready: u32,
    pub max_concurrent: u32,
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_flow_route(
        &self,
        run: Uuid,
        topic: &str,
        destination: &str,
        kind: &str,
        format: &str,
        channel: &str,
        request: Option<&str>,
        timeout: Option<u64>,
        descriptor: &str,
    ) -> io::Result<()> {
        let key = |name: &str| {
            super::partitions::scoped_topic_key(Some(run), name).map_err(io::Error::other)
        };
        self.conn.execute("INSERT INTO flow_routes(topic,run_uid,destination,kind,format,channel,request_topic,timeout_secs,descriptor) VALUES (?,?,?,?,?,?,?,?,?)", params![key(topic)?,run.to_string(), destination,kind,format,channel,request.map(key).transpose()?,timeout,descriptor]).map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn flow_route_descriptors(&self, run: Uuid) -> io::Result<Vec<serde_json::Value>> {
        self.conn
            .prepare("SELECT descriptor FROM flow_routes WHERE run_uid=? ORDER BY topic")
            .map_err(db_err)?
            .query_map([run.to_string()], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .map(|r| serde_json::from_str(&r.map_err(db_err)?).map_err(io::Error::other))
            .collect()
    }
    pub(crate) fn install_schedule(&self, run: Uuid, options: &Schedule) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO flow_schedules VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    run.to_string(),
                    options.no_worktree,
                    options.command,
                    options.plan_hash,
                    options.max_ready,
                    options.max_concurrent
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn tighten_flow_admission(
        &self,
        run: Uuid,
        ready: u32,
        concurrent: u32,
    ) -> io::Result<bool> {
        let id = run.to_string();
        self.event_transaction(|| {
            self.conn.execute("INSERT INTO flow_observed_limits(run_uid,max_ready) VALUES(?1,?2)
                ON CONFLICT(run_uid) DO UPDATE SET max_ready=excluded.max_ready WHERE max_ready<>excluded.max_ready",params![id,ready]).map_err(db_err)?;
            self.conn.query_row("SELECT count(*) <= (SELECT min(max_concurrent,?2) FROM flow_schedules WHERE run_uid=?1)
                FROM flow_tickets t WHERE t.run_uid=?1 AND (t.state='dispatching' OR (t.state='started'
                AND (EXISTS(SELECT 1 FROM session_attempts p WHERE p.attempt_uid=t.attempt_uid AND p.state<>'released') OR EXISTS(SELECT 1 FROM flow_remote_attempts d WHERE d.ticket=t.attempt_uid AND d.phase IN ('dispatching','running','uncertain','cancelling')) OR EXISTS(SELECT 1 FROM flow_native_turns v WHERE v.attempt_uid=t.attempt_uid AND v.phase IN ('offered','sent')))))",
                params![id,concurrent], |r|r.get(0)).map_err(db_err)
        })
    }
    pub(crate) fn schedule(&self, run: Uuid) -> io::Result<Option<Schedule>> {
        self.conn.query_row("SELECT no_worktree,command,plan_hash,max_ready,max_concurrent FROM flow_schedules WHERE run_uid=?1",
            [run.to_string()], |r| Ok(Schedule { no_worktree:r.get(0)?, command:r.get(1)?, plan_hash:r.get(2)?, max_ready:r.get(3)?, max_concurrent:r.get(4)? }))
            .optional().map_err(db_err)
    }

    pub(crate) fn add_flow_ticket(
        &self,
        run: Uuid,
        node: &str,
        replica: u32,
        name: &str,
        starter: bool,
    ) -> io::Result<()> {
        self.conn.execute("INSERT INTO flow_tickets(attempt_uid,run_uid,node_id,replica_index,agent_name,starter) VALUES (?1,?2,?3,?4,?5,?6)",
            params![Uuid::now_v7().to_string(),run.to_string(),node,replica,name,starter]).map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn flow_tickets(&self, run: Uuid) -> io::Result<Vec<FlowTicket>> {
        self.conn.prepare("SELECT attempt_uid,run_uid,node_id,replica_index,agent_name,state,ready_at_ms,reason FROM flow_tickets WHERE run_uid=?1 ORDER BY node_id,replica_index")
            .map_err(db_err)?.query_map([run.to_string()], ticket).map_err(db_err)?.collect::<Result<_,_>>().map_err(db_err)
    }

    pub(crate) fn flow_claim_live(&self, run: Uuid, attempt: Uuid) -> io::Result<bool> {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_tickets t JOIN event_pattern_runs r USING(run_uid)
            WHERE t.run_uid=?1 AND t.attempt_uid=?2 AND r.state='running' AND t.state='dispatching')",
            params![run.to_string(), attempt.to_string()], |r| r.get(0)).map_err(db_err)
    }

    pub(crate) fn claim_flow_ticket(&self, now: i64) -> io::Result<Option<FlowTicket>> {
        self.event_transaction(|| {
            // Promotion selects only assigned partitions with an unacknowledged message.
            // The partial index keeps the idle path independent of historical ticket count.
            self.conn.execute("UPDATE flow_tickets SET state='ready',ready_at_ms=?1 WHERE attempt_uid=(
                SELECT t.attempt_uid FROM flow_tickets t JOIN event_pattern_runs r USING(run_uid)
                JOIN flow_schedules s USING(run_uid)
                WHERE t.state='dormant' AND r.state='running'
                AND (SELECT COUNT(*) FROM flow_tickets q WHERE q.run_uid=t.run_uid AND q.state='ready') < min(s.max_ready,coalesce((SELECT max_ready FROM flow_observed_limits WHERE run_uid=t.run_uid),s.max_ready))
                AND (t.starter OR (
                EXISTS(SELECT 1 FROM flow_routes f WHERE f.run_uid=t.run_uid AND f.destination=t.node_id AND f.kind IN ('delegation','feed'))
                AND NOT EXISTS(SELECT 1 FROM flow_routes f WHERE f.run_uid=t.run_uid AND f.destination=t.node_id AND f.kind IN ('delegation','feed')
                    AND NOT EXISTS(SELECT 1 FROM bus_partition_messages m WHERE m.topic=f.topic))
                ) OR (NOT EXISTS(SELECT 1 FROM flow_routes f WHERE f.run_uid=t.run_uid) AND EXISTS(
                    SELECT 1 FROM bus_group_leases l JOIN bus_topics b ON b.topic=l.topic
                    WHERE l.consumer=t.agent_name AND b.run_uid=t.run_uid
                    AND EXISTS(SELECT 1 FROM bus_partition_messages m WHERE m.topic=l.topic
                        AND m.partition=l.partition AND m.offset>l.committed_offset))))
                ORDER BY r.created_at_ms,t.attempt_uid LIMIT 1)", [now]).map_err(db_err)?;
            self.conn.query_row("UPDATE flow_tickets SET state='dispatching',reason=NULL WHERE attempt_uid=(
                SELECT t.attempt_uid FROM flow_tickets t JOIN flow_schedules s USING(run_uid) JOIN event_pattern_runs r USING(run_uid)
                WHERE r.state='running' AND t.state='ready' AND t.retry_after_ms<=?1 AND (
                    SELECT count(*) FROM flow_tickets a WHERE a.run_uid=t.run_uid AND
                    (a.state='dispatching' OR (a.state='started' AND (EXISTS (
                       SELECT 1 FROM session_attempts p WHERE p.attempt_uid=a.attempt_uid AND p.state<>'released') OR EXISTS(SELECT 1 FROM flow_remote_attempts d WHERE d.ticket=a.attempt_uid AND d.phase IN ('dispatching','running','uncertain','cancelling')) OR EXISTS(SELECT 1 FROM flow_native_turns v WHERE v.attempt_uid=a.attempt_uid AND v.phase IN ('offered','sent'))))))
                    < s.max_concurrent
                ORDER BY t.ready_at_ms,t.attempt_uid LIMIT 1)
                RETURNING attempt_uid,run_uid,node_id,replica_index,agent_name,state,ready_at_ms,reason", [now], ticket)
                .optional().map_err(db_err)
        })
    }

    pub(crate) fn finish_flow_claim(
        &self,
        id: Uuid,
        state: &str,
        reason: Option<&str>,
        retry_after: i64,
    ) -> io::Result<()> {
        self.conn.execute("UPDATE flow_tickets SET state=?2,reason=?3,retry_after_ms=?4 WHERE attempt_uid=?1 AND state='dispatching'",
            params![id.to_string(),state,reason,retry_after]).map_err(db_err)?;
        Ok(())
    }

    /// Select only a holder journalled under the ticket's identity. Operator terminals and
    /// unrelated sessions in the same workspace can never appear in this cleanup queue.
    pub(crate) fn retiring_flow_holder(&self, now: i64) -> io::Result<Option<(Uuid, u64)>> {
        self.conn.query_row("SELECT t.attempt_uid,s.session_id FROM flow_tickets t
            JOIN event_pattern_runs r USING(run_uid) JOIN session_attempts s USING(attempt_uid)
            WHERE ((r.state IN ('stopped','failed','done') AND r.updated_at_ms<=?1-250) OR EXISTS(
                SELECT 1 FROM flow_completions c WHERE c.attempt_uid=t.attempt_uid AND c.finished_at_ms<=?1-250))
            AND s.state='running' AND t.retry_after_ms<=?1 ORDER BY r.updated_at_ms,t.attempt_uid LIMIT 1",
            [now],|r| Ok((uid(r,0)?,r.get(1)?))).optional().map_err(db_err)
    }

    pub(crate) fn defer_flow_cleanup(&self, attempt: Uuid, due: i64) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_tickets SET retry_after_ms=?2 WHERE attempt_uid=?1",
                params![attempt.to_string(), due],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn flow_attempt_reserved(&self, attempt: Uuid) -> io::Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_attempts WHERE attempt_uid=?1)",
                [attempt.to_string()],
                |r| r.get(0),
            )
            .map_err(db_err)
    }

    pub(crate) fn recover_flow_claims(&self) -> io::Result<()> {
        self.conn.execute_batch("UPDATE flow_tickets SET state=CASE
            WHEN EXISTS(SELECT 1 FROM flow_remote_attempts d WHERE d.ticket=flow_tickets.attempt_uid AND d.phase IN ('dispatching','running','uncertain','cancelling')) THEN 'started'
            WHEN EXISTS(SELECT 1 FROM flow_native_attempts n WHERE n.attempt_uid=flow_tickets.attempt_uid) THEN 'started'
            WHEN EXISTS(SELECT 1 FROM session_attempts s WHERE s.attempt_uid=flow_tickets.attempt_uid AND s.state='running') THEN 'started'
            WHEN EXISTS(SELECT 1 FROM session_attempts s WHERE s.attempt_uid=flow_tickets.attempt_uid) THEN 'uncertain'
            ELSE 'ready' END,reason='reconciled after daemon restart' WHERE state='dispatching';
            UPDATE event_pattern_runs SET state='stalled',reason='unconfirmed launch; inspect holder before retry' WHERE state='running'
            AND EXISTS(SELECT 1 FROM flow_tickets t WHERE t.run_uid=event_pattern_runs.run_uid AND t.state='uncertain');").map_err(db_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::event_runs::EventRunState as State;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn dormant_leases_survive_restart_and_only_eligible_replicas_awaken() {
        let path = std::env::temp_dir().join(format!("flow-tickets-{}", Uuid::now_v7()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let run = Uuid::now_v7();
        let db = Store::open(&path).unwrap();
        db.create_event_run(run, "ws", "proof", "{}", "go", "/tmp", None, 1)
            .unwrap();
        db.install_schedule(
            run,
            &Schedule {
                no_worktree: true,
                command: None,
                plan_hash: "pinned".into(),
                max_ready: 2,
                max_concurrent: 1,
            },
        )
        .unwrap();
        db.create_scoped_bus_topic("work", "ws", Some(run), "lead", 2, None, false, 1)
            .unwrap();
        db.add_flow_ticket(run, "lead", 0, "lead", true).unwrap();
        for (i, name) in ["first", "second"].into_iter().enumerate() {
            db.add_flow_ticket(run, "worker", i as u32, name, false)
                .unwrap();
            db.subscribe_group_member("work", "ws", Some(run), name, Some("workers"), 2)
                .unwrap();
        }
        db.set_event_run_state(run, State::Running, None, 3)
            .unwrap();
        let root = db.claim_flow_ticket(3).unwrap().unwrap();
        assert_eq!(root.node_id, "lead");
        assert!(db.claim_flow_ticket(4).unwrap().is_none());
        drop(db);
        let db = Store::open(&path).unwrap();
        db.recover_flow_claims().unwrap();
        let retry = db.claim_flow_ticket(5).unwrap().unwrap();
        assert_eq!(retry.attempt_uid, root.attempt_uid);
        assert_eq!(retry.ready_at_ms, root.ready_at_ms);
        db.finish_flow_claim(root.attempt_uid, "started", None, 0)
            .unwrap();
        let message = Uuid::now_v7();
        db.publish_scoped_message("work", "ws", Some(run), "lead", message, None, "go", 6)
            .unwrap();
        db.publish_scoped_message("work", "ws", Some(run), "lead", message, None, "go", 6)
            .unwrap();
        db.set_event_run_state(run, State::Paused, None, 7).unwrap();
        assert!(db.claim_flow_ticket(7).unwrap().is_none());
        db.set_event_run_state(run, State::Running, None, 8)
            .unwrap();
        let worker = db.claim_flow_ticket(9).unwrap().unwrap();
        assert_eq!(worker.node_id, "worker");
        db.finish_flow_claim(worker.attempt_uid, "ready", Some("memory"), 20)
            .unwrap();
        assert!(db.claim_flow_ticket(10).unwrap().is_none());
        let retry = db.claim_flow_ticket(20).unwrap().unwrap();
        assert_eq!(worker.attempt_uid, retry.attempt_uid);
        assert_eq!(worker.ready_at_ms, retry.ready_at_ms);
        assert!(db.flow_claim_live(run, worker.attempt_uid).unwrap());
        db.set_event_run_state(run, State::Stopped, None, 21)
            .unwrap();
        assert!(!db.flow_claim_live(run, worker.attempt_uid).unwrap());
        db.finish_flow_claim(worker.attempt_uid, "ready", None, 0)
            .unwrap();
        assert!(db.claim_flow_ticket(99).unwrap().is_none());
        let tickets = db.flow_tickets(run).unwrap();
        assert_eq!(tickets.iter().filter(|t| t.state == "cancelled").count(), 2);
        assert!(db.list_event_run_agents(run).unwrap().is_empty());
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
}
