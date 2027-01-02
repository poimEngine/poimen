use super::{Store, db_err, partitions::PartitionError};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::io;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    value: serde_json::Value,
}

impl Store {
    pub(super) fn validate_route_message(
        &self,
        topic: &str,
        sender: &str,
        key: Option<&str>,
        payload: &str,
        now: i64,
    ) -> Result<(), PartitionError> {
        let Some((format, channel, kind, active)) = self.conn.query_row(
            "SELECT f.format,f.channel,f.kind,EXISTS(SELECT 1 FROM flow_tickets t WHERE t.run_uid=f.run_uid
             AND t.agent_name=?2 AND t.state IN ('started','dispatching') AND NOT EXISTS
             (SELECT 1 FROM flow_completions c WHERE c.attempt_uid=t.attempt_uid)) FROM flow_routes f WHERE topic=?1",
            params![topic,sender], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,bool>(3)?)))
            .optional().map_err(db_err)? else {return Ok(())};
        let invalid = |message: &str| PartitionError::InvalidInput(message.into());
        if !active {
            return Err(invalid("the producing attempt is not active"));
        }
        let body: Envelope = serde_json::from_str(payload)
            .map_err(|_| invalid("expected a typed {format, value} delivery"))?;
        let valid = match channel.as_str() {
            "message" => body.value.as_str().is_some_and(|s| !s.trim().is_empty()),
            "structured" => body.value.is_object() || body.value.is_array(),
            "artifact" => body
                .value
                .as_str()
                .is_some_and(|s| s.parse::<Uuid>().is_ok()),
            _ => false,
        };
        if body.format != format || !valid {
            return Err(invalid(
                "delivery differs from the pinned port format or channel",
            ));
        }
        if kind == "reply" {
            let Some(correlation) = key else {
                return Err(invalid(
                    "a consultation reply must name the request message UUID as its routing key",
                ));
            };
            let waiting: bool = self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_consultations WHERE request_uid=? AND reply_topic=? AND state='waiting' AND due_ms>?)",
                params![correlation,topic,now], |r|r.get(0)).map_err(db_err)?;
            if !waiting {
                return Err(invalid("consultation missing, expired or already answered"));
            }
        }
        Ok(())
    }

    pub(crate) fn expire_flow_consultations(&self, now: i64) -> io::Result<()> {
        self.event_transaction(|| {
            self.conn.execute("UPDATE event_pattern_runs SET state='stalled',reason='consultation reply timed out',updated_at_ms=? WHERE state='running' AND run_uid IN
                (SELECT run_uid FROM flow_consultations WHERE state='waiting' AND due_ms<=?)", params![now, now]).map_err(db_err)?;
            self.conn.execute("UPDATE flow_consultations SET state='expired' WHERE state='waiting' AND due_ms<=?",[now]).map_err(db_err)?;
            Ok(())
        })
    }

    pub(crate) fn acknowledge_flow_node(
        &self,
        attempt: Uuid,
        summary: &str,
        now: i64,
    ) -> io::Result<bool> {
        self.conn.execute("INSERT OR IGNORE INTO flow_completions(attempt_uid,summary,finished_at_ms)
            SELECT t.attempt_uid,?2,?3 FROM flow_tickets t JOIN event_pattern_runs e USING(run_uid)
            WHERE t.attempt_uid=?1 AND t.state IN ('dispatching','started') AND e.state='running' AND NOT EXISTS
            (SELECT 1 FROM flow_routes f JOIN bus_topics b ON b.topic=f.topic WHERE f.run_uid=t.run_uid AND b.owner=t.agent_name
            AND f.kind IN ('feed','delegation','report') AND NOT EXISTS(SELECT 1 FROM bus_partition_messages m WHERE m.topic=f.topic))",
            params![attempt.to_string(),summary,now]).map_err(db_err)?;
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM flow_completions WHERE attempt_uid=?1 AND summary=?2)",
                params![attempt.to_string(), summary],
                |r| r.get(0),
            )
            .map_err(db_err)
    }

    pub(crate) fn flow_children_complete(&self, run: Uuid, coordinator: &str) -> io::Result<bool> {
        self.conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM flow_tickets t WHERE run_uid=? AND node_id<>? AND NOT EXISTS
            (SELECT 1 FROM flow_completions c WHERE c.attempt_uid=t.attempt_uid)) AND NOT EXISTS
            (SELECT 1 FROM flow_consultations WHERE run_uid=? AND state='waiting')",params![run.to_string(),coordinator,run.to_string()],|r|r.get(0)).map_err(db_err)
    }
}
