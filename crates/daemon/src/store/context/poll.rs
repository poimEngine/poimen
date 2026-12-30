//! Durable retry scheduling for origin receipts and worker lease checks.
//! The underlying grant and receipt remain the source of truth after a crash.
use super::*;

#[derive(Clone, Copy)]
pub(crate) enum Poll {
    Result,
    Lease,
}

impl Poll {
    fn kind(self) -> &'static str {
        match self {
            Self::Result => "result",
            Self::Lease => "lease",
        }
    }
    fn peer(self, s: &Scope) -> &str {
        match self {
            Self::Result => &s.machine,
            Self::Lease => &s.origin,
        }
    }
}

impl Store {
    /// Reserve a single due attempt while the caller holds the store mutex.
    /// Another thread can serve a healthy peer without waiting on a blocked
    /// socket. Contact failures delay that peer, not the rest of the fleet.
    pub(crate) fn next_context_poll(&self, poll: Poll, now: i64) -> Outcome<Option<Scope>> {
        let source = match poll {
            Poll::Result => {
                "SELECT g.attempt,g.scope,a.destination AS peer FROM context_grants g
                JOIN assignment_claims a ON g.assignment=a.uid
                LEFT JOIN result_receipts r ON r.attempt_uid=g.attempt AND r.fence=a.fence
                WHERE a.phase='committed' OR (r.result_uid IS NOT NULL AND
                    (r.ack_confirmed=0 OR (g.result IS NULL AND g.state!='revoked')))"
            }
            Poll::Lease => {
                "SELECT attempt,scope,origin AS peer FROM context_leases WHERE revoked=0 AND expires>?2"
            }
        };
        let query=format!("SELECT q.scope FROM ({source}) q
            LEFT JOIN context_polls p ON p.kind=?1 AND p.attempt=q.attempt
            WHERE coalesce(p.due,0)<=?2 AND NOT EXISTS (
                SELECT 1 FROM context_polls b WHERE b.kind=?1 AND b.peer=q.peer AND b.blocked_until>?2)
            ORDER BY coalesce(p.due,0),q.attempt LIMIT 1");
        let Some(raw) = self
            .conn
            .query_row(&query, params![poll.kind(), now], |r| r.get::<_, String>(0))
            .optional()
            .db()?
        else {
            return Ok(None);
        };
        let s: Scope = serde_json::from_str(&raw).db()?;
        self.conn.execute("INSERT INTO context_polls(kind,attempt,peer,due,failures,blocked_until)
            VALUES(?1,?2,?3,0,0,?4) ON CONFLICT(kind,attempt) DO UPDATE SET blocked_until=excluded.blocked_until",
            params![poll.kind(),s.attempt.to_string(),poll.peer(&s),now+90000]).db()?;
        Ok(Some(s))
    }

    pub(crate) fn finish_context_poll(
        &self,
        poll: Poll,
        s: &Scope,
        ok: bool,
        now: i64,
    ) -> Outcome<()> {
        self.conn
            .execute(
                "UPDATE context_polls SET
            due=?3+CASE WHEN ?4 THEN 3000 ELSE 3000 << min(failures,4) END,
            blocked_until=CASE WHEN ?4 THEN 0 ELSE ?3+(3000 << min(failures,4)) END,
            failures=CASE WHEN ?4 THEN 0 ELSE min(4,failures+1) END
            WHERE kind=?1 AND attempt=?2",
                params![poll.kind(), s.attempt.to_string(), now, ok],
            )
            .db()?;
        Ok(())
    }
}
