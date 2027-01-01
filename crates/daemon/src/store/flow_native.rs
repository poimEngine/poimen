use super::{Store, db_err};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;
use uuid::Uuid;

pub(crate) struct Work {
    pub thread: Uuid,
    pub attempt: Uuid,
    pub run: Uuid,
    pub workspace: String,
    pub agent: String,
    pub node: String,
    pub backend: String,
    pub close: bool,
}

pub(crate) struct Turn {
    pub id: Uuid,
    pub prompt: String,
    pub offered: bool,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResultBody {
    deliveries: Vec<Emission>,
    pub(super) complete: Option<String>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Emission {
    topic: String,
    format: String,
    value: Value,
    reply_to: Option<Uuid>,
}

fn uid(s: String) -> io::Result<Uuid> {
    s.parse().map_err(io::Error::other)
}

impl Store {
    pub(crate) fn open_native_attempt(
        &self,
        attempt: Uuid,
        thread: Uuid,
        backend: &str,
        seed: &str,
        coordinator: bool,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO flow_native_attempts(attempt_uid,thread_uid,backend,seed)
            SELECT attempt_uid,?2,?3,?4 FROM flow_tickets t JOIN event_pattern_runs r USING(run_uid)
            WHERE attempt_uid=?1 AND t.state='dispatching' AND r.state='running'",
                params![attempt.to_string(), thread.to_string(), backend, seed],
            )
            .map_err(db_err)?;
        if !self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_native_attempts WHERE attempt_uid=? AND thread_uid=? AND backend=? AND seed=?)",
            params![attempt.to_string(),thread.to_string(),backend,seed],|r| r.get::<_,bool>(0)).map_err(db_err)? {
            return Err(io::Error::other("admission withdrawn or changed"));
        }
        if coordinator {
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO flow_native_final_review(attempt_uid) VALUES(?)",
                    [attempt.to_string()],
                )
                .map_err(db_err)?;
        }
        Ok(())
    }

    /// Each process is recorded before launch. A thread without any attempt cannot have sent
    /// this accepted turn to a provider, even if the daemon stopped before it recorded delivery.
    pub(crate) fn undispatched_native_turn(&self, thread: Uuid) -> io::Result<Option<Uuid>> {
        let found = self
            .conn
            .query_row(
                "SELECT u.request_uid FROM flow_native_attempts n
             JOIN flow_native_turns u USING(attempt_uid)
             JOIN resources r ON r.uid=u.request_uid AND r.target=n.thread_uid
             WHERE n.thread_uid=?1 AND n.closed=0 AND u.phase IN ('offered','sent')
             AND r.kind='Turn' AND r.phase='working'
             AND NOT EXISTS(SELECT 1 FROM thread_attempts WHERE thread_uid=n.thread_uid)",
                [thread.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        found.map(uid).transpose()
    }

    pub(crate) fn native_work(&self, now: i64) -> io::Result<Option<Work>> {
        let row=self.conn.query_row("SELECT n.thread_uid,n.attempt_uid,t.run_uid,r.workspace,t.agent_name,t.node_id,n.backend,
            (r.state IN ('failed','done','stopped') OR c.attempt_uid IS NOT NULL) AS close
            FROM flow_native_attempts n JOIN flow_tickets t USING(attempt_uid) JOIN event_pattern_runs r USING(run_uid)
            LEFT JOIN flow_completions c USING(attempt_uid)
            WHERE n.closed=0 AND n.next_poll_ms<=? AND (close OR (t.state='started' AND r.state='running'))
            ORDER BY close DESC,n.next_poll_ms,n.attempt_uid LIMIT 1",[now],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))).optional().map_err(db_err)?;
        row.map(
            |(thread, attempt, run, workspace, agent, node, backend, close)| {
                Ok(Work {
                    thread: uid(thread)?,
                    attempt: uid(attempt)?,
                    run: uid(run)?,
                    workspace,
                    agent,
                    node,
                    backend,
                    close,
                })
            },
        )
        .transpose()
    }

    pub(crate) fn native_sleep(&self, thread: Uuid, until: i64, closed: bool) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_native_attempts SET next_poll_ms=?,closed=? WHERE thread_uid=?",
                params![until, closed, thread.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn native_turn(&self, w: &Work) -> io::Result<Option<Turn>> {
        let attempt = w.attempt.to_string();
        self.event_transaction(||{
            if let Some((id,prompt,phase))=self.conn.query_row("SELECT request_uid,prompt,phase FROM flow_native_turns WHERE attempt_uid=? AND phase IN ('offered','sent')",
                [&attempt],|r|Ok((r.get(0)?,r.get(1)?,r.get::<_,String>(2)?))).optional().map_err(db_err)? {
                return Ok(Some(Turn{id:uid(id)?,prompt,offered:phase=="offered"}));
            }
            let seed:Option<String>=self.conn.query_row("SELECT seed FROM flow_native_attempts WHERE attempt_uid=? AND NOT EXISTS(SELECT 1 FROM flow_native_turns WHERE attempt_uid=?)",params![attempt,attempt],|r|r.get(0)).optional().map_err(db_err)?;
            let mut stmt=self.conn.prepare("SELECT f.descriptor,m.message_uid,m.payload FROM flow_routes f JOIN bus_partition_messages m ON f.topic=m.topic
                WHERE f.run_uid=?1 AND f.destination=?2 AND NOT EXISTS(SELECT 1 FROM flow_native_seen s WHERE s.attempt_uid=?3 AND s.message_uid=m.message_uid)
                ORDER BY m.created_at_ms,m.message_uid LIMIT 5").map_err(db_err)?;
            let mut batch=vec![];
            let rows=stmt.query_map(params![w.run.to_string(),w.node,attempt],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).map_err(db_err)?;
            for row in rows {
                let (route,id,payload)=row.map_err(db_err)?;
                batch.push(json!({"route":serde_json::from_str::<Value>(&route)?,"message_uid":id,"payload":serde_json::from_str::<Value>(&payload)?}));
            }
            let final_review=seed.is_none() && self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_native_final_review WHERE attempt_uid=? AND notified=0)",[&attempt],|r|r.get::<_,bool>(0)).map_err(db_err)? && self.flow_children_complete(w.run,&w.node)?;
            if batch.is_empty() && seed.is_none() && !final_review {return Ok(None);}
            if final_review {self.conn.execute("UPDATE flow_native_final_review SET notified=1 WHERE attempt_uid=?",[&attempt]).map_err(db_err)?;}
            let request=Uuid::now_v7();
            let prompt=serde_json::to_string(&json!({"instructions":seed,"deliveries":batch,"all_children_completed":final_review}))?;
            if prompt.len()>poimen_protocol::v2::threads::MAX_MESSAGE/2 {return Err(io::Error::other("flow input exceeds native turn budget"));}
            self.conn.execute("INSERT INTO flow_native_turns VALUES(?,?,?,'offered')",params![request.to_string(),attempt,prompt]).map_err(db_err)?;
            for delivered in &batch {
                self.conn.execute("INSERT INTO flow_native_seen VALUES(?,?)",params![attempt,delivered["message_uid"].as_str()]).map_err(db_err)?;
            }
            Ok(Some(Turn{id:request,prompt,offered:true}))
        })
    }

    pub(crate) fn native_accepted(&self, id: Uuid) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_native_turns SET phase='sent' WHERE request_uid=? AND phase='offered'",
                [id.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn apply_native_turn(&self, w: &Work, id: Uuid, now: i64) -> io::Result<()> {
        let row = match self.resource(id) {
            Ok(row) => row,
            Err(super::ResourceError::Missing) => return Ok(()),
            Err(error) => return Err(io::Error::other(error.code())),
        };
        match row.status.phase.as_str() {
            "done" => {}
            "failed" | "cancelled" => {
                return Err(io::Error::other("provider turn failed or was cancelled"));
            }
            _ => return Ok(()),
        }
        let mut q=self.conn.prepare("SELECT json_extract(e.change,'$.text') FROM thread_events e JOIN thread_items i ON
            i.thread_uid=e.thread_uid AND i.turn_uid=e.turn_uid AND i.item=json_extract(e.change,'$.item')
            WHERE e.thread_uid=?1 AND e.turn_uid=?2 AND json_extract(e.change,'$.op')='item_text' AND json_extract(i.kind,'$')='agent_message'
            ORDER BY e.seq").map_err(db_err)?;
        let chunks = q
            .query_map(params![w.thread.to_string(), id.to_string()], |r| {
                r.get::<_, String>(0)
            })
            .map_err(db_err)?;
        let mut text = String::new();
        for chunk in chunks {
            let chunk = chunk.map_err(db_err)?;
            if text.len() + chunk.len() > 32 * 1024 {
                return Err(io::Error::other("flow response exceeds 32 KiB"));
            }
            text.push_str(&chunk);
        }
        let result: ResultBody = serde_json::from_str(&text)
            .map_err(|_| io::Error::other("provider response must be a flow result object"))?;
        self.event_transaction(||{
            if !self.get_event_run(w.run)?.is_some_and(|r|r.state==super::event_runs::EventRunState::Running){return Ok(());}
            self.apply_flow_result(w.attempt,Some(id),w.run,&w.agent,&w.node,&w.workspace,result,now)?;
            self.conn.execute("UPDATE flow_native_turns SET phase='applied',prompt='' WHERE request_uid=? AND phase='sent'",[id.to_string()]).map_err(db_err)?;
            Ok(())
        })
    }
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_flow_result(
        &self,
        attempt: Uuid,
        native_turn: Option<Uuid>,
        run_uid: Uuid,
        agent: &str,
        node: &str,
        workspace: &str,
        result: ResultBody,
        now: i64,
    ) -> io::Result<()> {
        if result.deliveries.len() > 64
            || result
                .complete
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 1024)
        {
            return Err(io::Error::other("flow response exceeds delivery bounds"));
        }

        let run = self
            .get_event_run(run_uid)?
            .ok_or_else(|| io::Error::other("run missing"))?;
        if run.state != super::event_runs::EventRunState::Running {
            return Ok(());
        }
        for d in result.deliveries {
            let payload = serde_json::to_string(&json!({"format":d.format,"value":d.value}))?;
            let allowed:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_routes f JOIN bus_topics b ON b.topic=f.topic WHERE f.run_uid=? AND b.logical_name=? AND b.owner=?)",
                    params![run_uid.to_string(),d.topic,agent],|r|r.get(0)).map_err(db_err)?;
            if !allowed {
                return Err(io::Error::other("output outside the approved node ports"));
            }
            let message = Uuid::now_v7();
            self.publish_scoped_message(
                &d.topic,
                workspace,
                Some(run_uid),
                agent,
                message,
                d.reply_to.map(|u| u.to_string()).as_deref(),
                &payload,
                now,
            )
            .map_err(io::Error::other)?;
            if let Some(turn) = native_turn {
                self.conn.execute(
                    "INSERT INTO flow_native_output_refs(message_uid,attempt_uid,turn_uid,sha256) VALUES(?,?,?,?)",
                    params![message.to_string(), attempt.to_string(), turn.to_string(),
                            crate::controllers::patterns::result_hash(&payload)],
                ).map_err(db_err)?;
            }
        }
        if let Some(summary) = result.complete {
            let flow = poimen_domain::flow::Flow::from_json(run.flow_json.as_bytes())
                .map_err(io::Error::other)?;
            if node == flow.coordinator && !self.flow_children_complete(run_uid, node)? {
                return Err(io::Error::other(
                    "coordinator completed before its children",
                ));
            }
            if !self.acknowledge_flow_node(attempt, &summary, now)? {
                return Err(io::Error::other("node completed before its outputs"));
            }
            if node == flow.coordinator {
                self.set_event_run_state(
                    run_uid,
                    super::event_runs::EventRunState::Done,
                    Some(&summary),
                    now,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn native_path(&self, attempt: Uuid) -> io::Result<Option<Option<String>>> {
        self.conn
            .query_row(
                "SELECT cwd FROM flow_native_paths WHERE attempt_uid=?",
                [attempt.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }
    pub(crate) fn reserve_native_path(&self, attempt: Uuid) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO flow_native_paths VALUES(?,NULL)",
                [attempt.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn complete_native_path(&self, attempt: Uuid, cwd: &str) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_native_paths SET cwd=? WHERE attempt_uid=?",
                params![cwd, attempt.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn native_thread_for(&self, attempt: Uuid) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT thread_uid FROM flow_native_attempts WHERE attempt_uid=?",
                [attempt.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }
}
