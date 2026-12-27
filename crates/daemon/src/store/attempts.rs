//! Durable local start effects. A committed identity gates delivery of the
//! launch frame. Neither commands nor environment values enter the journal.
use super::{Store, db_err};
use poimen_domain::session::SessionId;
use poimen_protocol::SessionTopology;
use poimen_sdk::{AdmissionRequest, ResourceRole};
use rusqlite::{OptionalExtension, params};
use std::io;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Process {
    pub pid: u32,
    pub birth: String,
}

impl Process {
    pub(crate) fn gone(&self) -> bool {
        poimen_local::process_gone(self.pid)
            || poimen_local::process_birth(self.pid).is_ok_and(|birth| birth != self.birth)
    }
    pub(crate) fn verify(&self, pid: u32) -> io::Result<()> {
        if self.pid != pid || self.birth != poimen_local::process_birth(pid)? {
            return Err(io::Error::other("holder process changed"));
        }
        Ok(())
    }
}

pub(crate) struct Attempt {
    pub uid: Uuid,
    pub session: SessionId,
    pub reservation: AdmissionRequest,
    pub topology: SessionTopology,
    pub holder: Option<Process>,
    pub child: Option<u32>,
}

pub(crate) struct Slot {
    pub uid: Uuid,
    pub queued: bool,
    /// Only a live policy selection can depart from FIFO.
    pub selected: Option<u64>,
}

#[derive(Clone, Copy)]
pub(crate) struct Ticket {
    pub position: u64,
    pub first: bool,
    pub deadline_ms: u64,
}

impl Store {
    pub(crate) fn expire_queue(&self) -> io::Result<()> {
        let now = queue_now()?;
        self.conn
            .execute(
                "DELETE FROM capacity_queue WHERE deadline_ms<=?1 OR deadline_ms>?1+750",
                [now],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Keep a crashed caller's place only within the original short admission
    /// window. The caller must present matching arguments and pass policy again.
    pub(crate) fn slot(&self, rid: Option<&str>, digest: &str) -> io::Result<Option<Slot>> {
        self.expire_queue()?;
        let prior: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT attempt_uid,args_digest FROM capacity_queue WHERE request_id=?1",
                [rid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((uid, stored)) = prior {
            if stored != digest {
                return Ok(None);
            }
            return Ok(Some(Slot {
                selected: None,
                uid: parse_uid(&uid)?,
                queued: true,
            }));
        }
        Ok(Some(Slot {
            uid: Uuid::now_v7(),
            selected: None,
            queued: false,
        }))
    }

    pub(crate) fn enqueue(
        &self,
        uid: Uuid,
        rid: Option<&str>,
        digest: &str,
        remaining_ms: u64,
    ) -> io::Result<bool> {
        self.conn
            .execute(
                "INSERT INTO capacity_queue(attempt_uid,request_id,args_digest,deadline_ms)
            SELECT ?1,?2,?3,?4 WHERE (SELECT count(*) FROM capacity_queue)<?5",
                params![
                    uid.to_string(),
                    rid,
                    digest,
                    queue_now()? + remaining_ms,
                    crate::queue::CAPACITY
                ],
            )
            .map(|n| n == 1)
            .map_err(db_err)
    }
    pub(crate) fn queue_ticket(&self, uid: Uuid) -> io::Result<Option<Ticket>> {
        self.expire_queue()?;
        self.conn
            .query_row(
                "SELECT position, position=(SELECT min(position) FROM capacity_queue), deadline_ms
            FROM capacity_queue WHERE attempt_uid=?1",
                [uid.to_string()],
                |r| {
                    Ok(Ticket {
                        position: r.get(0)?,
                        first: r.get(1)?,
                        deadline_ms: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }
    pub(crate) fn dequeue(&self, uid: Uuid) -> io::Result<()> {
        self.conn
            .execute(
                "DELETE FROM capacity_queue WHERE attempt_uid=?1",
                [uid.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn reserve(
        &self,
        slot: &Slot,
        session: SessionId,
        rid: Option<&str>,
        digest: &str,
        reservation: &AdmissionRequest,
        topology: &SessionTopology,
    ) -> io::Result<bool> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        if slot.queued {
            let Some(ticket) = self.queue_ticket(slot.uid)? else {
                return Ok(false);
            };
            if !slot
                .selected
                .map_or(ticket.first, |pos| pos == ticket.position)
            {
                return Ok(false);
            }
            self.dequeue(slot.uid)?;
        }
        if let Some(rid) = rid {
            self.begin_request(rid, session)?;
            tx.execute(
                "INSERT INTO create_digests VALUES(?1,?2)",
                params![rid, digest],
            )
            .map_err(db_err)?;
        }
        let role = match reservation.role {
            ResourceRole::Lead => "lead",
            ResourceRole::Active => "active",
            ResourceRole::Worker => "worker",
            ResourceRole::Idle => "idle",
        };
        tx.execute("INSERT INTO session_attempts(attempt_uid,session_id,request_id,role,bytes,topology,state)
          VALUES(?1,?2,?3,?4,?5,?6,'reserved')",
          params![slot.uid.to_string(),session.number(),rid,role,reservation.estimated_bytes,serde_json::to_string(topology)?]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    pub(crate) fn bind_process(&self, uid: Uuid, process: &Process) -> io::Result<()> {
        let n = self
            .conn
            .execute(
                "UPDATE session_attempts SET state='spawned', holder_pid=?2,birth=?3
          WHERE attempt_uid=?1 AND state='reserved'",
                params![uid.to_string(), process.pid, process.birth],
            )
            .map_err(db_err)?;
        if n != 1 {
            return Err(io::Error::other("stale launch reservation"));
        }
        Ok(())
    }

    /// Receipt and capacity transition share one commit. A later HELLO can
    /// resolve an ambiguous receipt for this exact process, never an old PID.
    pub(crate) fn confirm(&self, uid: Uuid, process: &Process, child: u32) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let key = uid.to_string();
        let changed = tx
            .execute(
                "UPDATE session_attempts SET state='running',child_pid=?4 WHERE attempt_uid=?1
            AND holder_pid=?2 AND birth=?3 AND state='spawned'",
                params![key, process.pid, process.birth, child],
            )
            .map_err(db_err)?;
        if changed == 0
            && !tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_attempts WHERE attempt_uid=?1
            AND holder_pid=?2 AND birth=?3 AND child_pid=?4 AND state='running')",
                    params![key, process.pid, process.birth, child],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db_err)?
        {
            return Err(io::Error::other("start identity mismatch"));
        }
        tx.execute(
            "UPDATE create_requests SET status='completed',error_msg=NULL
            WHERE request_id=(SELECT request_id FROM session_attempts WHERE attempt_uid=?1)
            AND status IN ('in_flight','ambiguous')",
            [key],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn release(&self, uid: Uuid, failed: Option<&str>) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let key = uid.to_string();
        if tx
            .execute(
                "UPDATE session_attempts SET state='released' WHERE attempt_uid=?1
            AND state<>'released'",
                [&key],
            )
            .map_err(db_err)?
            == 1
        {
            let (outcome, message) = match failed {
                Some(e) => ("failed", e),
                None => (
                    "ambiguous",
                    "holder disappeared before confirmation; check the original work",
                ),
            };
            tx.execute(
                "UPDATE create_requests SET status=?2,error_msg=?3
                WHERE request_id=(SELECT request_id FROM session_attempts WHERE attempt_uid=?1)
                AND status='in_flight'",
                params![key, outcome, message],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    pub(crate) fn released(&self, id: SessionId) -> io::Result<bool> {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM session_attempts WHERE session_id=?1 AND state='released')",
            [id.number()],|r|r.get(0)).map_err(db_err)
    }

    pub(crate) fn attempts(&self) -> io::Result<Vec<Attempt>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT attempt_uid,session_id,role,bytes,topology,holder_pid,birth,child_pid
            FROM session_attempts WHERE state<>'released'",
            )
            .map_err(db_err)?;
        let mut rows = stmt.query([]).map_err(db_err)?;
        let mut attempts = vec![];
        while let Some(row) = rows.next().map_err(db_err)? {
            let role = match row.get::<_, String>(2).map_err(db_err)?.as_str() {
                "lead" => ResourceRole::Lead,
                "active" => ResourceRole::Active,
                "worker" => ResourceRole::Worker,
                "idle" => ResourceRole::Idle,
                _ => return Err(io::Error::other("invalid stored reservation role")),
            };
            let holder = match row.get(5).map_err(db_err)? {
                Some(pid) => Some(Process {
                    pid,
                    birth: row.get(6).map_err(db_err)?,
                }),
                None => None,
            };
            attempts.push(Attempt {
                uid: parse_uid(&row.get::<_, String>(0).map_err(db_err)?)?,
                session: SessionId::new(row.get(1).map_err(db_err)?),
                reservation: AdmissionRequest {
                    role,
                    estimated_bytes: row.get(3).map_err(db_err)?,
                },
                topology: serde_json::from_str(&row.get::<_, String>(4).map_err(db_err)?)?,
                holder,
                child: row.get(7).map_err(db_err)?,
            });
        }
        Ok(attempts)
    }
}

/// Queue deadlines use the monotonic clock: a wall-clock step must not drop live tickets.
fn queue_now() -> io::Result<u64> {
    poimen_local::deadline::monotonic_ms()
}

fn parse_uid(text: &str) -> io::Result<Uuid> {
    Uuid::parse_str(text).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RequestOutcome;
    use poimen_domain::topology::MachineId;

    #[test]
    fn queue_deadlines_follow_the_monotonic_clock() {
        let root = std::env::temp_dir().join(format!("poimen-{}", Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(&root).unwrap();
        let uid = Uuid::now_v7();
        let before = queue_now().unwrap();
        assert!(store.enqueue(uid, None, &"b".repeat(64), 500).unwrap());
        store.expire_queue().unwrap();
        let deadline: u64 = store
            .conn
            .query_row("SELECT deadline_ms FROM capacity_queue", [], |r| r.get(0))
            .unwrap();
        // A wall-clock timestamp is about 1.7e12 ms; this one is boot-relative.
        assert!((before + 500..=queue_now().unwrap() + 500).contains(&deadline));
        assert!(store.queue_ticket(uid).unwrap().unwrap().first);
    }

    #[test]
    fn non_head_reservation_requires_its_own_live_selection() {
        let root = std::env::temp_dir().join(format!("poimen-{}", Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(&root).unwrap();
        let digest = "a".repeat(64);
        let first = Uuid::now_v7();
        let mut slot = store.slot(None, &digest).unwrap().unwrap();
        let topology = SessionTopology {
            machine: MachineId::local(),
            workspace: "w1".parse().unwrap(),
            tab: "w1:t1".parse().unwrap(),
            pane: "w1:p1".parse().unwrap(),
        };
        let request = crate::admission::estimate(ResourceRole::Lead);
        let reserve = |slot: &Slot| {
            store
                .reserve(slot, SessionId::new(1), None, &digest, &request, &topology)
                .unwrap()
        };
        assert!(store.enqueue(first, None, &digest, 750).unwrap());
        assert!(store.enqueue(slot.uid, None, &digest, 750).unwrap());
        slot.queued = true;
        assert!(!reserve(&slot));
        slot.selected = Some(store.queue_ticket(first).unwrap().unwrap().position);
        assert!(!reserve(&slot));
        slot.selected = Some(store.queue_ticket(slot.uid).unwrap().unwrap().position);
        assert!(reserve(&slot));
        assert!(!reserve(&slot));
        assert!(store.queue_ticket(first).unwrap().unwrap().first);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replay_keeps_role_and_receipt_and_fences_old_effects() {
        let root = std::env::temp_dir().join(format!("poimen-{}", Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let mut store = Store::open(&root).unwrap();
        let digest = "a".repeat(64);
        let rid = Some("role-agent");
        let slot = store.slot(rid, &digest).unwrap().unwrap();
        let id = SessionId::new(1);
        let topology = SessionTopology {
            machine: MachineId::local(),
            workspace: "w1".parse().unwrap(),
            tab: "w1:t1".parse().unwrap(),
            pane: "w1:p1".parse().unwrap(),
        };
        let request = crate::admission::estimate(ResourceRole::Lead);
        assert!(
            store
                .reserve(&slot, id, rid, &digest, &request, &topology)
                .unwrap()
        );
        let process = Process {
            pid: 4321,
            birth: "boot:1".into(),
        };
        let reused = Process {
            pid: 4321,
            birth: "boot:2".into(),
        };
        store.bind_process(slot.uid, &process).unwrap();
        assert!(store.bind_process(slot.uid, &reused).is_err());
        assert!(store.confirm(slot.uid, &reused, 43).is_err());
        store.rebuild_projection().unwrap();
        let pending = store.attempts().unwrap().pop().unwrap();
        assert_eq!(pending.uid, slot.uid);
        assert_eq!(pending.reservation, request);
        assert_eq!(pending.topology, topology);
        store.confirm(slot.uid, &process, 43).unwrap();
        assert!(store.confirm(slot.uid, &process, 44).is_err());
        store.release(slot.uid, None).unwrap();
        store.release(slot.uid, None).unwrap();
        store.rebuild_projection().unwrap();
        assert!(store.attempts().unwrap().is_empty());
        assert!(store.confirm(slot.uid, &process, 43).is_err());
        assert_eq!(
            store.lookup_request("role-agent").unwrap(),
            Some(RequestOutcome::Completed { session: id })
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
