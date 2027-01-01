//! Destination receipts fence duplicate preparation, including across daemon restarts.
use super::{Error, Result, Store};
use poimen_protocol::delegation::{DelegationReply, LaunchId};
use poimen_protocol::library_mesh::NodeRef;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

impl Store {
    /// At daemon startup the existing holder adoption pass has already reconciled
    /// create receipts. Bind only a journalled holder for this exact launch.
    pub(crate) fn recover_library_dispatches(&self) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("UPDATE remote_attempts AS r SET holder_uid=c.session_id,phase='running'
            FROM library_dispatch d JOIN session_attempts s ON s.attempt_uid=d.attempt
            JOIN create_requests c ON c.request_id=s.request_id AND c.session_id='s'||s.session_id
            WHERE r.origin=d.peer AND r.assignment_uid=d.assignment AND r.fence=d.fence
              AND r.attempt_uid=d.attempt AND r.commit_request_id=c.request_id AND c.status='completed'
              AND r.phase IN ('spawn_intended','ambiguous') AND r.holder_uid IS NULL",[])?;
        tx.execute("UPDATE remote_reservations SET phase='consumed' WHERE phase='held' AND attempt_uid IN (
            SELECT r.attempt_uid FROM remote_attempts r JOIN library_dispatch d ON d.attempt=r.attempt_uid
            WHERE r.phase='running' AND r.holder_uid IS NOT NULL)",[])?;
        tx.commit()
    }

    pub(crate) fn cancelled_library_holders(
        &self,
    ) -> rusqlite::Result<Vec<(String, Uuid, Uuid, u64)>> {
        let mut stmt=self.conn.prepare("SELECT d.peer,d.assignment,d.attempt,d.fence FROM library_dispatch d JOIN remote_attempts r
            ON r.attempt_uid=d.attempt WHERE d.cancelled AND r.phase='running' AND r.holder_uid IS NOT NULL")?;
        stmt.query_map([], |r| {
            let parsed = |i| {
                Uuid::parse_str(&r.get::<_, String>(i)?).map_err(|_| rusqlite::Error::InvalidQuery)
            };
            Ok((r.get(0)?, parsed(1)?, parsed(2)?, r.get(3)?))
        })?
        .collect()
    }

    pub(crate) fn dispatch_receipt(
        &self,
        peer: &str,
        launch: LaunchId,
        fingerprint: &str,
    ) -> Result<Option<DelegationReply>> {
        let row=self.conn.query_row(
            "SELECT peer,attempt,assignment,fence,fingerprint,cancelled,reply FROM library_dispatch
             WHERE attempt=?1 OR (peer=?2 AND assignment=?3)",
            params![launch.attempt_uid.to_string(),peer,launch.assignment_uid.to_string()],
            |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,u64>(3)?,r.get::<_,String>(4)?,r.get::<_,bool>(5)?,r.get::<_,Option<String>>(6)?))
        ).optional()?;
        let Some((owner, attempt, assignment, fence, original, cancelled, receipt)) = row else {
            return Ok(None);
        };
        if owner != peer
            || attempt != launch.attempt_uid.to_string()
            || assignment != launch.assignment_uid.to_string()
            || fence != launch.fence
            || original != fingerprint
        {
            return Err(Error::Conflict);
        }
        let reply = if cancelled {
            DelegationReply::Refused {
                code: "cancelled".into(),
                message: "dispatch cancelled".into(),
            }
        } else if let Some(json) = receipt {
            serde_json::from_str(&json).map_err(|_| Error::Invalid("invalid dispatch receipt"))?
        } else {
            DelegationReply::Refused {
                code: "ambiguous".into(),
                message: "dispatch already received; query assignment status".into(),
            }
        };
        Ok(Some(reply))
    }

    /// Called under the daemon's store lock before private files or a holder are created.
    pub(crate) fn begin_library_dispatch(
        &self,
        peer: &str,
        launch: LaunchId,
        fingerprint: &str,
        node: &NodeRef,
        expires: i64,
        now: i64,
    ) -> Result<Option<DelegationReply>> {
        if expires <= now {
            return Err(Error::Forbidden);
        }
        if let Some(reply) = self.dispatch_receipt(peer, launch, fingerprint)? {
            return Ok(Some(reply));
        }
        // Expired context can never authorize another launch. Retain cancellation
        // while an uncertain or active holder still needs reconciliation.
        self.conn.execute("DELETE FROM library_dispatch WHERE expires<=? AND NOT EXISTS(
            SELECT 1 FROM remote_attempts a WHERE a.attempt_uid=library_dispatch.attempt AND (library_dispatch.cancelled OR a.phase NOT IN ('failed_before_start','finished')))",[now])?;
        let count: usize =
            self.conn
                .query_row("SELECT COUNT(*) FROM library_dispatch", [], |r| r.get(0))?;
        if count >= super::MAX_REVISIONS {
            return Err(Error::Quota);
        }
        self.conn.execute("INSERT INTO library_dispatch(attempt,peer,assignment,fence,fingerprint,node,expires) VALUES(?,?,?,?,?,?,?)",
            params![launch.attempt_uid.to_string(),peer,launch.assignment_uid.to_string(),launch.fence,fingerprint,serde_json::to_string(node).map_err(|_|Error::Invalid("invalid node reference"))?,expires])?;
        Ok(None)
    }

    pub(crate) fn dispatch_node(&self, peer: &str, attempt: Uuid) -> Result<NodeRef> {
        let json: String = self.conn.query_row(
            "SELECT node FROM library_dispatch WHERE attempt=? AND peer=? AND NOT cancelled",
            (attempt.to_string(), peer),
            |r| r.get(0),
        )?;
        serde_json::from_str(&json).map_err(|_| Error::Invalid("invalid pinned dispatch"))
    }

    pub(crate) fn library_dispatch_state(
        &self,
        peer: &str,
        attempt: Uuid,
    ) -> rusqlite::Result<Option<bool>> {
        self.conn
            .query_row(
                "SELECT cancelled FROM library_dispatch WHERE peer=? AND attempt=?",
                (peer, attempt.to_string()),
                |r| r.get(0),
            )
            .optional()
    }
    pub(crate) fn dispatch_cancelled(&self, attempt: Uuid) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT cancelled FROM library_dispatch WHERE attempt=?",
                [attempt.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub(crate) fn cancel_library_dispatch(
        &self,
        peer: &str,
        assignment: Uuid,
        attempt: Uuid,
        fence: u64,
    ) -> Result<bool> {
        Ok(self.conn.execute("UPDATE library_dispatch SET cancelled=1 WHERE peer=? AND assignment=? AND attempt=? AND fence=?",
            params![peer,assignment.to_string(),attempt.to_string(),fence])?==1)
    }

    pub(crate) fn finish_library_dispatch(
        &self,
        attempt: Uuid,
        reply: &DelegationReply,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE library_dispatch SET reply=? WHERE attempt=? AND cancelled=0 AND reply IS NULL",
            (
                serde_json::to_string(reply)
                    .map_err(|_| Error::Invalid("invalid dispatch receipt"))?,
                attempt.to_string(),
            ),
        )? == 1)
    }
}
