//! Durable SQLite store (`<state_dir>/state.db`, mode `0600`) for:
//! - Idempotent create-request recovery across daemon crashes (#61)
//! - Bounded inter-agent communication buffer / mailbox and workspace broadcasts (#107)
//! - Durable wait registrations between coordinating agents (#107)

use poimen_domain::access::{AccessGrant, AccessRole, ActorId, GrantId};
use poimen_domain::bus::{MAX_MAILBOX_RETENTION, MessageId, MessageKind, WaitId};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{PaneId, WorkspaceId};
use poimen_protocol::{AgentInfo, AgentMessageInfo, MessageKindInfo, WaitInfo, WaitStatusInfo};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) mod context;
pub(crate) mod coordination;
mod location;
pub use location::state_db_path;

pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOutcome {
    InFlight { session: SessionId },
    Completed { session: SessionId },
    Failed { message: String },
    Ambiguous { session: SessionId, message: String },
}

pub(crate) mod assignments;
pub(crate) mod attachments;
pub(crate) mod attempts;
pub(crate) mod autonomy;
pub(crate) mod backlog;
pub(crate) mod capacity;
mod effects;
pub(crate) mod evidence;
pub(crate) mod issue_threads;
pub(crate) mod results;
pub use effects::{Receipt, ResourceCommand};
mod canvas;
pub(crate) mod clients;
pub(crate) mod event_runs;
pub(crate) mod flow_native;
pub(crate) mod flow_origins;
pub(crate) mod flow_remote;
mod flow_routes;
pub(crate) mod flow_tickets;
mod journal;
pub(crate) mod ledger;
pub(crate) mod library;
pub mod library_mesh;
mod lifecycle;
pub(crate) mod partitions;
pub(crate) mod patterns;
pub mod peers;
pub(crate) mod plugins;
pub(crate) mod pr_feedback;
pub(crate) mod pulls;
pub(crate) mod quota_history;
pub(crate) mod schedules;
pub(crate) mod threads;
pub(crate) mod worktrees;
use journal::Journal;
pub use threads::{ThreadAttempt, ThreadError, ThreadRecord};
mod resources;
pub use resources::ResourceError;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RequestReconcileReport {
    pub recovered_completed: Vec<String>,
    pub marked_ambiguous: Vec<String>,
}

pub struct Store {
    conn: Connection,
    _writer: fs::File,
    mailbox_writes: std::cell::Cell<u16>,
}

fn db_err(e: rusqlite::Error) -> io::Error {
    io::Error::other(format!("sqlite error: {e}"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Store {
    /// Acquire the private writer lock before moving or opening any durable state.
    pub fn open(runtime_dir: &Path) -> io::Result<Self> {
        location::open(runtime_dir)
    }

    fn initialize(conn: &Connection) -> io::Result<()> {
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db_err)?;
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(db_err)?;
        if version > 1 {
            return Err(io::Error::other(format!(
                "unsupported state schema {version}"
            )));
        }
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;
             BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS create_requests (
                 request_id    TEXT PRIMARY KEY,
                 status        TEXT NOT NULL,
                 session_id    TEXT,
                 error_msg     TEXT,
                 created_at_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS agent_messages (
                 id            INTEGER PRIMARY KEY AUTOINCREMENT,
                 workspace     TEXT NOT NULL,
                 from_pane     TEXT NOT NULL,
                 to_pane       TEXT,
                 kind          TEXT NOT NULL,
                 payload       TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 acked_by_json TEXT NOT NULL DEFAULT '[]'
             );
             CREATE INDEX IF NOT EXISTS idx_agent_messages_ws_id
                 ON agent_messages (workspace, id);
             CREATE TABLE IF NOT EXISTS agent_waits (
                 id                 INTEGER PRIMARY KEY AUTOINCREMENT,
                 workspace          TEXT NOT NULL,
                 waiter_pane        TEXT NOT NULL,
                 awaited_panes_json TEXT NOT NULL,
                 reason             TEXT NOT NULL,
                 status             TEXT NOT NULL,
                 outcome            TEXT,
                 created_at_ms      INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_agent_waits_ws_waiter
                 ON agent_waits (workspace, waiter_pane, id);
             CREATE TABLE IF NOT EXISTS access_grants (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 writer INTEGER NOT NULL CHECK(writer IN (0,1)),
                 state TEXT NOT NULL CHECK(state IN ('pending','active','revoking','revoked'))
             );
             CREATE INDEX IF NOT EXISTS grants_by_session ON access_grants(session_id,id);
             CREATE TABLE IF NOT EXISTS coordination_denials (
                 id INTEGER PRIMARY KEY, created_at_ms INTEGER NOT NULL,
                 actor_pane TEXT, operation TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS agent_policies (
                 pane TEXT PRIMARY KEY, session TEXT NOT NULL, attempt TEXT NOT NULL, root TEXT NOT NULL,
                 depth INTEGER NOT NULL, cwd TEXT NOT NULL, policy TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_policy_root ON agent_policies(root);
             CREATE INDEX IF NOT EXISTS idx_policy_attempt ON agent_policies(attempt);
             CREATE TABLE IF NOT EXISTS agent_deliveries (
                 producer TEXT NOT NULL, recipient TEXT NOT NULL, result_key TEXT NOT NULL,
                 wait_id INTEGER UNIQUE REFERENCES agent_waits(id), message_id TEXT, payload TEXT,
                 PRIMARY KEY(producer,recipient,result_key)
             );
             CREATE UNIQUE INDEX IF NOT EXISTS idx_delivery_message
                 ON agent_deliveries(message_id) WHERE message_id IS NOT NULL;
             CREATE TABLE IF NOT EXISTS agent_evidence (
                 producer TEXT NOT NULL, recipient TEXT NOT NULL, result_key TEXT NOT NULL,
                 attempt_uid TEXT NOT NULL, input_revision TEXT NOT NULL, format TEXT NOT NULL,
                 sha256 TEXT, accepted_at_ms INTEGER, acknowledged_at_ms INTEGER,
                 PRIMARY KEY(producer,recipient,result_key),
                 FOREIGN KEY(producer,recipient,result_key)
                     REFERENCES agent_deliveries(producer,recipient,result_key)
             );
             -- Older daemons share this database. Never let a plain exchange
             -- publish unverified bytes or resolve a negotiated dependency.
             CREATE TRIGGER IF NOT EXISTS guard_evidence_payload
             BEFORE UPDATE OF payload ON agent_deliveries
             WHEN EXISTS(SELECT 1 FROM agent_evidence
                   WHERE producer=OLD.producer AND recipient=OLD.recipient
                   AND result_key=OLD.result_key AND sha256 IS NULL)
             BEGIN SELECT RAISE(ABORT,'evidence required'); END;
             CREATE TRIGGER IF NOT EXISTS guard_evidence_resolution
             BEFORE UPDATE OF status ON agent_waits WHEN NEW.status='resolved'
             AND EXISTS(SELECT 1 FROM agent_deliveries d JOIN agent_evidence e
                   USING(producer,recipient,result_key)
                   WHERE d.wait_id=NEW.id AND e.accepted_at_ms IS NULL)
             BEGIN SELECT RAISE(ABORT,'evidence required'); END;
             CREATE INDEX IF NOT EXISTS idx_pending_waits
                 ON agent_waits(workspace,waiter_pane) WHERE status='pending';
             CREATE TABLE IF NOT EXISTS agents (
                 workspace     TEXT NOT NULL,
                 name          TEXT NOT NULL,
                 session_id    TEXT NOT NULL,
                 pane_id       TEXT NOT NULL,
                 provider      TEXT,
                 role          TEXT,
                 model         TEXT,
                 worktree_path TEXT,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (workspace, name)
             );
             CREATE TABLE IF NOT EXISTS labels (
                 target TEXT PRIMARY KEY,
                 scope  TEXT NOT NULL,
                 label  TEXT NOT NULL
             );",
        )
        .map_err(db_err)?;
        conn.execute_batch(include_str!("store/library.sql"))
            .map_err(db_err)?;
        conn.execute_batch(include_str!("store/resources.sql"))
            .map_err(db_err)?;
        // Idempotent schema migration for pre-existing state.db files.
        for col in ["role", "model", "worktree_path"] {
            let present: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agents') WHERE name=?1)",
                    [col],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if !present {
                conn.execute(&format!("ALTER TABLE agents ADD COLUMN {col} TEXT"), [])
                    .map_err(db_err)?;
            }
        }
        conn.execute_batch(include_str!("store/library_mesh.sql"))
            .map_err(db_err)?;
        conn.execute_batch(peers::SCHEMA).map_err(db_err)?;
        conn.execute_batch(clients::SCHEMA).map_err(db_err)?;
        conn.execute_batch(assignments::SCHEMA).map_err(db_err)?;
        conn.execute_batch(capacity::SCHEMA).map_err(db_err)?;
        conn.execute_batch(autonomy::SCHEMA).map_err(db_err)?;
        conn.execute_batch(results::SCHEMA).map_err(db_err)?;
        conn.execute_batch(ledger::SCHEMA).map_err(db_err)?;
        conn.execute_batch(partitions::SCHEMA).map_err(db_err)?;
        partitions::migrate(conn)?;
        conn.execute_batch(event_runs::SCHEMA).map_err(db_err)?;
        conn.execute_batch(backlog::SCHEMA).map_err(db_err)?;
        quota_history::init_schema(conn).map_err(db_err)?;
        conn.execute_batch(pulls::SCHEMA).map_err(db_err)?;
        conn.execute_batch(plugins::SCHEMA).map_err(db_err)?;
        conn.execute_batch(pr_feedback::SCHEMA).map_err(db_err)?;
        conn.execute_batch(issue_threads::SCHEMA).map_err(db_err)?;
        conn.execute_batch(schedules::SCHEMA).map_err(db_err)?;
        let migrate_flow_grants = !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='flow_chat_grants' AND type='table')",
            [], |row| row.get::<_,bool>(0)).map_err(db_err)?;
        conn.execute_batch(threads::SCHEMA).map_err(db_err)?;
        conn.execute_batch(flow_tickets::SCHEMA).map_err(db_err)?;
        conn.execute_batch(canvas::SCHEMA).map_err(db_err)?;
        // Older flow threads can recover their grant only from the confirmed run's immutable review.
        if migrate_flow_grants {
            conn.execute_batch(include_str!("store/restore_flow_grants.sql"))
                .map_err(db_err)?;
        }
        conn.execute_batch(context::SCHEMA).map_err(db_err)?;
        conn.execute_batch(attachments::SCHEMA).map_err(db_err)?;
        attachments::expire(conn)?;
        conn.execute_batch(worktrees::SCHEMA).map_err(db_err)?;
        conn.install_journal().map_err(db_err)?;
        conn.execute_batch("PRAGMA user_version=1; COMMIT;")
            .map_err(db_err)
    }

    // Allocate before contacting the holder. A failed or interrupted delivery
    // consumes the ID too, so no later grant can inherit a live writer.
    pub(crate) fn reserve_grant(
        &self,
        session: SessionId,
        actor: ActorId,
        role: AccessRole,
    ) -> io::Result<AccessGrant> {
        let n = self.conn.query_row(
            "INSERT INTO access_grants(session_id,actor,writer,state) VALUES(?1,?2,?3,'pending') RETURNING id",
            params![session.to_string(),actor.as_str(),role.can_write()], |row| row.get::<_,u64>(0),
        ).map_err(db_err)?;
        Ok(AccessGrant {
            id: GrantId::new(n),
            session,
            actor,
            role,
            revoked: false,
        })
    }

    pub(crate) fn activate_grant(&self, id: GrantId) -> io::Result<()> {
        let count = self
            .conn
            .execute(
                "UPDATE access_grants SET state='active' WHERE id=?1 AND state='pending'",
                params![id.number()],
            )
            .map_err(db_err)?;
        if count == 1 {
            Ok(())
        } else {
            Err(io::Error::other("grant no longer pending"))
        }
    }

    pub(crate) fn begin_revocation(&self, session: SessionId, id: GrantId) -> io::Result<bool> {
        self.conn.execute(
            "UPDATE access_grants SET state='revoking' WHERE session_id=?1 AND id=?2 AND state IN ('pending','active','revoking')",
            params![session.to_string(),id.number()],
        ).map(|count| count==1).map_err(db_err)
    }

    pub(crate) fn finish_revocation(&self, id: GrantId) -> io::Result<()> {
        self.conn.execute(
            "UPDATE access_grants SET state='revoked' WHERE id=?1 AND state IN ('pending','revoking')",
            params![id.number()],
        ).map(|_| ()).map_err(db_err)
    }

    pub(crate) fn withdrawal_pending(&self, session: SessionId, id: GrantId) -> io::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM access_grants WHERE session_id=?1 AND id=?2 AND state IN ('pending','revoking'))",
            params![session.to_string(), id.number()], |row| row.get(0),
        ).map_err(db_err)
    }

    pub(crate) fn interrupted_grants(&self, session: SessionId) -> io::Result<Vec<GrantId>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM access_grants WHERE session_id=?1 AND state IN ('pending','revoking')"
        ).map_err(db_err)?;
        stmt.query_map([session.to_string()], |r| Ok(GrantId::new(r.get(0)?)))
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)
    }

    pub(crate) fn list_grants(&self, session: SessionId) -> io::Result<Vec<AccessGrant>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, actor, writer, state FROM access_grants WHERE session_id=?1 AND state!='pending' ORDER BY id"
        ).map_err(db_err)?;
        let mut rows = stmt.query([session.to_string()]).map_err(db_err)?;
        let mut grants = Vec::new();
        while let Some(row) = rows.next().map_err(db_err)? {
            let actor: String = row.get(1).map_err(db_err)?;
            let writer: bool = row.get(2).map_err(db_err)?;
            let state: String = row.get(3).map_err(db_err)?;
            grants.push(AccessGrant {
                session,
                id: GrantId::new(row.get(0).map_err(db_err)?),
                actor: ActorId::parse(&actor).map_err(io::Error::other)?,
                role: if writer {
                    AccessRole::Writer
                } else {
                    AccessRole::Observer
                },
                // Never report a confirmed revocation before the holder replies.
                revoked: state == "revoked",
            });
        }
        Ok(grants)
    }

    pub fn lookup_request(&self, request_id: &str) -> io::Result<Option<RequestOutcome>> {
        let row: Option<(String, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT status, session_id, error_msg FROM create_requests WHERE request_id = ?1",
                params![request_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;

        let Some((status, session_raw, error_msg)) = row else {
            return Ok(None);
        };
        let parse_sid = |raw: Option<String>| -> io::Result<SessionId> {
            raw.and_then(|s| s.parse::<SessionId>().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "corrupt session_id"))
        };
        let outcome = match status.as_str() {
            "in_flight" => RequestOutcome::InFlight {
                session: parse_sid(session_raw)?,
            },
            "completed" => RequestOutcome::Completed {
                session: parse_sid(session_raw)?,
            },
            "failed" => RequestOutcome::Failed {
                message: error_msg.unwrap_or_else(|| "request failed".to_string()),
            },
            "ambiguous" => RequestOutcome::Ambiguous {
                session: parse_sid(session_raw)?,
                message: error_msg.unwrap_or_else(|| {
                    "interrupted create request requires operator review".to_string()
                }),
            },
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown request status {other:?}"),
                ));
            }
        };
        Ok(Some(outcome))
    }

    pub(crate) fn conflicting_create(&self, request_id: &str, digest: &str) -> io::Result<bool> {
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM create_digests WHERE request_id=?1 AND args_digest<>?2)",
            params![request_id,digest], |row| row.get(0)
        ).map_err(db_err)
    }

    pub fn begin_request(&self, request_id: &str, session: SessionId) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT INTO create_requests (request_id, status, session_id, error_msg, created_at_ms)
                 VALUES (?1, 'in_flight', ?2, NULL, ?3)",
                params![request_id, session.to_string(), now_ms() as i64],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn complete_request(&self, request_id: &str, session: SessionId) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE create_requests SET status = 'completed', session_id = ?2, error_msg = NULL
                 WHERE request_id = ?1",
                params![request_id, session.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn fail_request(&self, request_id: &str, message: &str) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE create_requests SET status = 'failed', error_msg = ?2 WHERE request_id = ?1",
                params![request_id, message],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Reconcile any create requests left `in_flight` when a previous daemon exited abruptly.
    ///
    /// If the pre-allocated session was adopted as a live holder, mark it `completed` so retries
    /// return that existing session. Otherwise mark it `ambiguous` so retries surface explicit
    /// uncertainty instead of launching a duplicate shell.
    pub fn reconcile_in_flight(
        &self,
        adopted_sessions: &BTreeSet<SessionId>,
    ) -> io::Result<RequestReconcileReport> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT request_id, session_id FROM create_requests WHERE status = 'in_flight'",
            )
            .map_err(db_err)?;
        let rows: Vec<(String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        drop(stmt);

        let mut report = RequestReconcileReport::default();
        for (req_id, sid_raw) in rows {
            let sid = sid_raw.and_then(|s| s.parse::<SessionId>().ok());
            if let Some(s) = sid
                && adopted_sessions.contains(&s)
            {
                self.conn
                    .execute(
                        "UPDATE create_requests SET status = 'completed', error_msg = NULL WHERE request_id = ?1",
                        params![&req_id],
                    )
                    .map_err(db_err)?;
                report.recovered_completed.push(req_id);
            } else {
                self.conn
                    .execute(
                        "UPDATE create_requests
                         SET status = 'ambiguous',
                             error_msg = 'daemon restarted while create request was in flight; review before retrying'
                         WHERE request_id = ?1",
                        params![&req_id],
                    )
                    .map_err(db_err)?;
                report.marked_ambiguous.push(req_id);
            }
        }
        self.recover_library_dispatches().map_err(db_err)?;
        Ok(report)
    }

    /// Append a structured message to the bounded durable buffer for `workspace`.
    pub fn send_message(
        &self,
        workspace: WorkspaceId,
        from: PaneId,
        to: Option<PaneId>,
        kind: MessageKind,
        payload: &str,
    ) -> io::Result<AgentMessageInfo> {
        poimen_domain::bus::validate_payload(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let ts = now_ms();
        let ws_str = workspace.to_string();
        let from_str = from.to_string();
        let to_str = to.map(|p| p.to_string());
        let row_id = journal::atomic(&self.conn, || {
            self.conn.execute(
                "INSERT INTO agent_messages (workspace, from_pane, to_pane, kind, payload, created_at_ms, acked_by_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]')",
                params![ws_str, from_str, to_str, kind.as_str(), payload, ts as i64],
            )?;
            let row_id = self.conn.last_insert_rowid() as u64;
            // Keep the newest messages in this workspace, including when
            // message IDs from other workspaces interleave.
            self.conn.execute(
                "DELETE FROM agent_messages WHERE workspace=?1 AND id <= (
                    SELECT id FROM agent_messages WHERE workspace=?1
                    ORDER BY id DESC LIMIT 1 OFFSET ?2
                )",
                params![ws_str, MAX_MAILBOX_RETENTION as i64],
            )?;
            self.mailbox_changed()?;
            Ok(row_id)
        }).map_err(db_err)?;

        Ok(AgentMessageInfo {
            id: MessageId::new(row_id).to_string(),
            workspace,
            from,
            to,
            kind: to_kind_info(kind),
            payload: payload.to_owned(),
            created_at_ms: ts,
            acked: false,
        })
    }

    // Opening the store also compacts it. Count acknowledgements as writes
    // so a quiet mailbox with many readers cannot accumulate stale versions.
    fn mailbox_changed(&self) -> rusqlite::Result<()> {
        let n = self.mailbox_writes.get() + 1;
        if n >= 1_000 {
            journal::compact(&self.conn)?;
            self.mailbox_writes.set(0);
        } else {
            self.mailbox_writes.set(n);
        }
        Ok(())
    }

    /// Read messages addressed directly to `pane` or broadcast to `workspace`, in monotonic order.
    pub fn read_messages(
        &self,
        workspace: WorkspaceId,
        pane: PaneId,
        unread_only: bool,
        limit: Option<u32>,
    ) -> io::Result<Vec<AgentMessageInfo>> {
        let mut out = Vec::new();
        self.visit_messages(workspace, pane, unread_only, limit, None, |_, row| {
            out.push(row);
            true
        })?;
        Ok(out)
    }

    /// Stop at the first row that exceeds the caller's byte budget. Filter
    /// unread messages before counting them against the logical item limit.
    pub(crate) fn visit_messages(
        &self,
        workspace: WorkspaceId,
        pane: PaneId,
        unread_only: bool,
        limit: Option<u32>,
        cursor: Option<poimen_protocol::PageCursor>,
        mut accept: impl FnMut(u64, AgentMessageInfo) -> bool,
    ) -> io::Result<u64> {
        if limit == Some(0) {
            return Ok(0);
        }
        let cursor = match cursor {
            Some(cursor) => cursor,
            None => poimen_protocol::PageCursor {
                after: 0,
                through: self
                    .conn
                    .query_row(
                        "SELECT COALESCE(MAX(id), 0) FROM agent_messages WHERE workspace = ?1",
                        [workspace.to_string()],
                        |row| row.get::<_, u64>(0),
                    )
                    .map_err(db_err)?,
            },
        };
        let ws_str = workspace.to_string();
        let pane_str = pane.to_string();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, from_pane, to_pane, kind, payload, created_at_ms, acked_by_json
                 FROM agent_messages
                 WHERE workspace = ?1 AND (to_pane IS NULL OR to_pane = ?2)
                 AND id > ?3 AND id <= ?4 ORDER BY id ASC",
            )
            .map_err(db_err)?;

        let rows = stmt
            .query_map(
                params![ws_str, pane_str, cursor.after, cursor.through],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )
            .map_err(db_err)?;

        let max_items = limit.map(|l| l as usize).unwrap_or(usize::MAX);
        let mut count = 0;
        for row in rows {
            let (id, from_raw, to_raw, kind_raw, payload, ts, acked_json) = row.map_err(db_err)?;
            let acked_by: Vec<String> = serde_json::from_str(&acked_json).unwrap_or_default();
            let acked = acked_by.iter().any(|p| p == &pane_str);
            if unread_only && acked {
                continue;
            }
            let from: PaneId = from_raw
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
            let to = match to_raw {
                Some(raw) => Some(
                    raw.parse::<PaneId>()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?,
                ),
                None => None,
            };
            let kind = MessageKind::parse(&kind_raw).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad message kind {kind_raw:?}"),
                )
            })?;
            let message = AgentMessageInfo {
                id: MessageId::new(id as u64).to_string(),
                workspace,
                from,
                to,
                kind: to_kind_info(kind),
                payload,
                created_at_ms: ts as u64,
                acked,
            };
            count += 1;
            if !accept(id as u64, message) || count >= max_items {
                break;
            }
        }
        Ok(cursor.through)
    }

    /// Record acknowledgement of `message_id` by `pane` (verifying workspace ownership).
    pub fn ack_message(&self, message_id: MessageId, pane: PaneId) -> io::Result<AckResult> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let row: Option<(String, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT workspace, to_pane, acked_by_json FROM agent_messages WHERE id = ?1",
                params![message_id.number() as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;

        // Keep a receipt even after mailbox retention has evicted this message.
        let receipt = tx
            .execute(
                "UPDATE agent_evidence SET acknowledged_at_ms=COALESCE(acknowledged_at_ms,?1)
             WHERE (producer,recipient,result_key) IN (
                SELECT producer,recipient,result_key FROM agent_deliveries
                WHERE message_id=?2 AND recipient=?3
             ) AND sha256 IS NOT NULL",
                params![now_ms() as i64, message_id.to_string(), pane.to_string()],
            )
            .map_err(db_err)?;
        let Some((ws_raw, to_raw, acked_json)) = row else {
            tx.commit().map_err(db_err)?;
            return Ok(if receipt == 1 {
                AckResult::Acked
            } else {
                AckResult::NotFound
            });
        };
        let pane_str = pane.to_string();
        if ws_raw != pane.workspace().to_string() {
            return Ok(AckResult::ScopeDenied);
        }
        if let Some(target) = to_raw
            && target != pane_str
        {
            return Ok(AckResult::ScopeDenied);
        }

        let mut acked_by: Vec<String> = serde_json::from_str(&acked_json).unwrap_or_default();
        if !acked_by.iter().any(|p| p == &pane_str) {
            acked_by.push(pane_str);
            let encoded = serde_json::to_string(&acked_by)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.conn
                .execute(
                    "UPDATE agent_messages SET acked_by_json = ?2 WHERE id = ?1",
                    params![message_id.number() as i64, encoded],
                )
                .map_err(db_err)?;
            self.mailbox_changed().map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(AckResult::Acked)
    }

    pub fn register_wait(
        &self,
        workspace: WorkspaceId,
        waiter: PaneId,
        awaited: &[PaneId],
        reason: &str,
    ) -> io::Result<WaitInfo> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let wait = self.insert_wait(workspace, waiter, awaited, reason, false)?;
        tx.commit().map_err(db_err)?;
        Ok(wait)
    }

    /// The caller holds the writer transaction. A result already in hand
    /// resolves in this same transaction and never contributes a blocking edge.
    fn insert_wait(
        &self,
        workspace: WorkspaceId,
        waiter: PaneId,
        awaited: &[PaneId],
        reason: &str,
        ready: bool,
    ) -> io::Result<WaitInfo> {
        poimen_domain::bus::validate_wait_scope(workspace, waiter, awaited)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let ts = now_ms();
        let awaited_strs: Vec<String> = awaited.iter().map(ToString::to_string).collect();
        let awaited_json = serde_json::to_string(&awaited_strs)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        // UNION visits a pane once, including when a legacy database already has a cycle.
        if !ready
            && self
                .conn
                .query_row(
                    "WITH RECURSIVE reachable(pane) AS (
                SELECT value FROM json_each(?1)
                UNION
                SELECT edge.value FROM reachable
                JOIN agent_waits w ON w.workspace=?2 AND w.waiter_pane=reachable.pane
                JOIN json_each(w.awaited_panes_json) edge
                WHERE w.status='pending'
             ) SELECT EXISTS(SELECT 1 FROM reachable WHERE pane=?3)",
                    params![awaited_json, workspace.to_string(), waiter.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(db_err)?
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "wait cycle"));
        }
        self.conn
            .execute(
                "INSERT INTO agent_waits (workspace, waiter_pane, awaited_panes_json, reason, status, outcome, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'pending', NULL, ?5)",
                params![
                    workspace.to_string(),
                    waiter.to_string(),
                    awaited_json,
                    reason,
                    ts as i64
                ],
            )
            .map_err(db_err)?;
        let row_id = self.conn.last_insert_rowid() as u64;
        Ok(WaitInfo {
            id: WaitId::new(row_id).to_string(),
            workspace,
            waiter,
            awaited: awaited_strs,
            reason: reason.to_owned(),
            status: WaitStatusInfo::Pending,
            outcome: None,
            created_at_ms: ts,
        })
    }

    pub fn update_wait(
        &self,
        wait_id: WaitId,
        new_status: WaitStatusInfo,
        outcome: &str,
    ) -> io::Result<Option<WaitInfo>> {
        let status_str = match new_status {
            WaitStatusInfo::Pending => "pending",
            WaitStatusInfo::Resolved => "resolved",
            WaitStatusInfo::Canceled => "canceled",
        };
        let changed = self
            .conn
            .execute(
                "UPDATE agent_waits SET status = ?2, outcome = ?3 WHERE id = ?1
                 AND (NOT EXISTS (SELECT 1 FROM agent_deliveries WHERE wait_id = ?1)
                      OR (status = 'pending' AND ?2 = 'canceled'))",
                params![wait_id.number() as i64, status_str, outcome],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_wait(wait_id)
    }

    pub fn get_wait(&self, wait_id: WaitId) -> io::Result<Option<WaitInfo>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, workspace, waiter_pane, awaited_panes_json, reason, status, outcome, created_at_ms
                 FROM agent_waits WHERE id = ?1",
                params![wait_id.number() as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        row.map(parse_wait_row).transpose()
    }

    pub fn list_waits(
        &self,
        workspace: WorkspaceId,
        waiter: Option<PaneId>,
    ) -> io::Result<Vec<WaitInfo>> {
        let ws_str = workspace.to_string();
        let mut out = Vec::new();
        if let Some(w) = waiter {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, workspace, waiter_pane, awaited_panes_json, reason, status, outcome, created_at_ms
                     FROM agent_waits
                     WHERE workspace = ?1 AND waiter_pane = ?2
                     ORDER BY id ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![ws_str, w.to_string()], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                })
                .map_err(db_err)?;
            for r in rows {
                out.push(parse_wait_row(r.map_err(db_err)?)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, workspace, waiter_pane, awaited_panes_json, reason, status, outcome, created_at_ms
                     FROM agent_waits
                     WHERE workspace = ?1
                     ORDER BY id ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![ws_str], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                })
                .map_err(db_err)?;
            for r in rows {
                out.push(parse_wait_row(r.map_err(db_err)?)?);
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_agent(
        &self,
        name: &str,
        session: SessionId,
        workspace: WorkspaceId,
        pane: PaneId,
        provider: Option<&str>,
        role: Option<&str>,
        model: Option<&str>,
        worktree_path: Option<&str>,
    ) -> Result<AgentInfo, RegisterAgentError> {
        let ts = now_ms();
        let res = self.conn.execute(
            "INSERT INTO agents (workspace, name, session_id, pane_id, provider, role, model, worktree_path, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                workspace.to_string(),
                name,
                session.to_string(),
                pane.to_string(),
                provider,
                role,
                model,
                worktree_path,
                ts as i64
            ],
        );
        match res {
            Ok(_) => Ok(AgentInfo {
                name: name.to_owned(),
                session,
                workspace,
                pane,
                provider: provider.map(str::to_owned),
                role: role.map(str::to_owned),
                model: model.map(str::to_owned),
                worktree_path: worktree_path.map(str::to_owned),
                created_at_ms: ts,
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(RegisterAgentError::DuplicateName)
            }
            Err(e) => Err(RegisterAgentError::Io(db_err(e))),
        }
    }

    /// Set or clear the display name of `target`. `scope` groups siblings: a name is unique within it.
    /// Returns `Ok(false)` when a sibling already uses the name.
    pub fn set_label(&self, target: &str, scope: &str, label: Option<&str>) -> io::Result<bool> {
        let Some(label) = label else {
            self.conn
                .execute("DELETE FROM labels WHERE target=?1", [target])
                .map_err(db_err)?;
            return Ok(true);
        };
        let taken: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM labels WHERE scope=?1 AND label=?2 AND target<>?3)",
                [scope, label, target],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if taken {
            return Ok(false);
        }
        self.conn
            .execute(
                "INSERT INTO labels(target,scope,label) VALUES(?1,?2,?3)
                 ON CONFLICT(target) DO UPDATE SET label=excluded.label",
                [target, scope, label],
            )
            .map_err(db_err)?;
        Ok(true)
    }

    pub(crate) fn clear_closed_labels(
        &self,
        target: poimen_protocol::TopologyEntry,
    ) -> io::Result<()> {
        let id = target
            .tab
            .map_or_else(|| target.workspace.to_string(), |t| t.to_string());
        self.conn
            .execute(
                "DELETE FROM labels WHERE target=?1 OR target GLOB ?2",
                [&id, &format!("{id}:*")],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn list_labels(&self) -> io::Result<BTreeMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT target,label FROM labels")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_err)?;
        rows.map(|r| r.map_err(db_err)).collect()
    }

    pub fn list_agents(&self, workspace: Option<WorkspaceId>) -> io::Result<Vec<AgentInfo>> {
        let mut out = Vec::new();
        type AgentRow = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
        );
        let mut collect = |row: AgentRow| -> io::Result<()> {
            let (ws_raw, name, sid_raw, pane_raw, provider, role, model, worktree_path, ts) = row;
            let workspace: WorkspaceId = ws_raw
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
            let session: SessionId = sid_raw
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
            let pane: PaneId = pane_raw
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
            out.push(AgentInfo {
                name,
                session,
                workspace,
                pane,
                provider,
                role,
                model,
                worktree_path,
                created_at_ms: ts as u64,
            });
            Ok(())
        };

        if let Some(ws) = workspace {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT workspace, name, session_id, pane_id, provider, role, model, worktree_path, created_at_ms
                     FROM agents WHERE workspace = ?1 ORDER BY created_at_ms ASC, name ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![ws.to_string()], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })
                .map_err(db_err)?;
            for r in rows {
                collect(r.map_err(db_err)?)?;
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT workspace, name, session_id, pane_id, provider, role, model, worktree_path, created_at_ms
                     FROM agents ORDER BY workspace ASC, created_at_ms ASC, name ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })
                .map_err(db_err)?;
            for r in rows {
                collect(r.map_err(db_err)?)?;
            }
        }
        Ok(out)
    }
}

#[derive(Debug)]
pub enum RegisterAgentError {
    DuplicateName,
    Io(io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckResult {
    Acked,
    NotFound,
    ScopeDenied,
}

#[allow(clippy::type_complexity)]
fn parse_wait_row(
    row: (
        i64,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
    ),
) -> io::Result<WaitInfo> {
    let (id, ws_raw, waiter_raw, awaited_json, reason, status_raw, outcome, ts) = row;
    let workspace: WorkspaceId = ws_raw
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
    let waiter: PaneId = waiter_raw
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}")))?;
    let awaited: Vec<String> = serde_json::from_str(&awaited_json).unwrap_or_default();
    let status = match status_raw.as_str() {
        "pending" => WaitStatusInfo::Pending,
        "resolved" => WaitStatusInfo::Resolved,
        "canceled" => WaitStatusInfo::Canceled,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown wait status {other:?}"),
            ));
        }
    };
    Ok(WaitInfo {
        id: WaitId::new(id as u64).to_string(),
        workspace,
        waiter,
        awaited,
        reason,
        status,
        outcome,
        created_at_ms: ts as u64,
    })
}

pub fn from_kind_info(k: MessageKindInfo) -> MessageKind {
    match k {
        MessageKindInfo::Brief => MessageKind::Brief,
        MessageKindInfo::Update => MessageKind::Update,
        MessageKindInfo::Deliverable => MessageKind::Deliverable,
        MessageKindInfo::Question => MessageKind::Question,
        MessageKindInfo::System => MessageKind::System,
    }
}

pub fn to_kind_info(k: MessageKind) -> MessageKindInfo {
    match k {
        MessageKind::Brief => MessageKindInfo::Brief,
        MessageKind::Update => MessageKindInfo::Update,
        MessageKind::Deliverable => MessageKindInfo::Deliverable,
        MessageKind::Question => MessageKindInfo::Question,
        MessageKind::System => MessageKindInfo::System,
    }
}

impl Store {
    /// Open an independent reader for an already authorized subscription.
    pub fn watch_reader(
        &self,
        scope: crate::watch::Scope,
    ) -> Result<crate::watch::Reader, crate::watch::Error> {
        crate::watch::Reader::open(&self.conn, scope)
    }
}
