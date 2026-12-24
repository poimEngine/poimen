//! Conversations. The thread and its turns are resources without any text. The
//! title, the folder and the content live here, in tables that the event log
//! never copies, because nothing can be removed from that log.
use super::{ResourceError, Store, db_err, now_ms, resources};
use poimen_domain::{
    resource::{Mutation, Rejection, Resource, Spec, Status},
    session::SessionId,
    thread::{
        AgentEvent, Ending, ItemKind, MAX_EVENT_TEXT, MAX_ITEM_NAME, MAX_THREAD_TITLE, THREAD_MARK,
        ThreadChange, ThreadEvent, chunks, clip,
    },
    topology::{MachineId, WorkspaceId},
};
use poimen_protocol::{MAX_FRAME_LEN, v2::ENVELOPE_BUDGET};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

// `bytes` counts what the thread takes from the quota. An attempt is one agent
// process, and `processed` is the last frame of its holder that was applied.
pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS threads (
        uid TEXT PRIMARY KEY, title TEXT NOT NULL, cwd BLOB NOT NULL,
        created_at_ms INTEGER NOT NULL, seq INTEGER NOT NULL, bytes INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_attempts (
        uid TEXT PRIMARY KEY, thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        session_id TEXT NOT NULL, provider_session TEXT, processed INTEGER NOT NULL,
        ended INTEGER NOT NULL CHECK(ended IN (0,1))
    ) STRICT;
    CREATE INDEX IF NOT EXISTS thread_attempt_owner ON thread_attempts(thread_uid);
    CREATE UNIQUE INDEX IF NOT EXISTS one_live_thread_attempt
        ON thread_attempts(thread_uid) WHERE ended=0;
    CREATE TABLE IF NOT EXISTS thread_items (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL, item TEXT NOT NULL, kind TEXT NOT NULL,
        state TEXT NOT NULL CHECK(state IN ('open','full','closed')),
        PRIMARY KEY(thread_uid,turn_uid,item)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_events (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        seq INTEGER NOT NULL CHECK(seq>0), turn_uid TEXT NOT NULL, change TEXT NOT NULL,
        PRIMARY KEY(thread_uid,seq)
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS one_active_turn ON resources(target)
        WHERE kind='Turn' AND phase='working'
        AND json_extract(spec,'$.poimen_thread')='v1';
";
/// What a row costs besides its text, so that many tiny events also count.
const EVENT_COST: i64 = 160;

#[derive(Debug)]
pub enum ThreadError {
    Missing,
    /// Another turn or agent process is active, or the UID is taken.
    Conflict,
    /// The user has to delete something. Nothing is deleted for them.
    QuotaExceeded,
    /// Frames are applied in order. `expected` is the next one.
    Gap {
        expected: u64,
    },
    /// The change does not fit the state of its turn or item.
    Invalid,
    /// Deleted, but a reader keeps the old log in use. Repeat the deletion.
    Busy,
    /// The cursor is ahead of the thread.
    CursorExpired,
    Resource(ResourceError),
}

impl ThreadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing => "not_found",
            Self::Conflict => "conflict",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Gap { .. } => "out_of_order",
            Self::Invalid => "invalid_request",
            Self::Busy => "busy",
            Self::CursorExpired => "cursor_expired",
            Self::Resource(e) => e.code(),
        }
    }
}

impl From<ResourceError> for ThreadError {
    fn from(error: ResourceError) -> Self {
        match error {
            ResourceError::Missing => Self::Missing,
            ResourceError::Rejected(Rejection::Conflict) => Self::Conflict,
            other => Self::Resource(other),
        }
    }
}
impl From<Rejection> for ThreadError {
    fn from(error: Rejection) -> Self {
        ResourceError::Rejected(error).into()
    }
}
impl From<rusqlite::Error> for ThreadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Resource(error.into())
    }
}
impl From<serde_json::Error> for ThreadError {
    fn from(error: serde_json::Error) -> Self {
        Self::Resource(error.into())
    }
}

type Result<T> = std::result::Result<T, ThreadError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRecord {
    pub resource: Resource,
    pub title: String,
    pub cwd: PathBuf,
    pub created_at_ms: i64,
    /// The last event.
    pub seq: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadAttempt {
    pub thread: Uuid,
    pub session: String,
    pub provider_session: Option<String>,
    pub processed: u64,
    pub ended: bool,
}

fn valid_title(title: &str) -> bool {
    title.len() <= MAX_THREAD_TITLE && !title.chars().any(char::is_control)
}

fn valid_item(item: &str) -> Result<()> {
    if item.is_empty() || item.len() > MAX_ITEM_NAME {
        return Err(ThreadError::Invalid);
    }
    Ok(())
}

fn resource(
    uid: Uuid,
    kind: &str,
    owner: &MachineId,
    workspace: WorkspaceId,
    target: Option<Uuid>,
    phase: &str,
) -> Result<Resource> {
    let mut spec = Spec::from_iter([(THREAD_MARK.into(), json!("v1"))]);
    if let Some(target) = target {
        spec.insert("target".into(), json!(target));
    }
    let now = now_ms() as i64;
    let name = kind.to_lowercase();
    let mut row = Resource::new(uid, kind.into(), owner.clone(), workspace, name, spec, now)?;
    row.status.phase = phase.into();
    row.status.observed_generation = row.generation;
    Ok(row)
}

fn read_kind(db: &Connection, uid: Uuid, kind: &str) -> Result<Resource> {
    let row = resources::read(db, uid)?;
    if row.kind != kind || !row.spec.contains_key(THREAD_MARK) {
        return Err(ThreadError::Missing);
    }
    Ok(row)
}

fn change(
    tx: &Transaction<'_>,
    owner: &MachineId,
    row: &Resource,
    change: Mutation,
) -> Result<Resource> {
    let version = row.resource_version;
    let (row, op) = row.transition(owner, version, change, now_ms() as i64)?;
    resources::write(tx, &row, version, op)?;
    Ok(row)
}

fn observe(
    tx: &Transaction<'_>,
    owner: &MachineId,
    row: &Resource,
    phase: &str,
    reason: &str,
) -> Result<()> {
    let status = Status {
        phase: phase.into(),
        observed_generation: row.generation,
        conditions: vec![],
        reason: reason.into(),
        // The clock can go back. A change must still look like one.
        updated_at: (now_ms() as i64).max(row.status.updated_at + 1),
    };
    change(tx, owner, row, Mutation::Observe(status)).map(|_| ())
}

fn append(tx: &Transaction<'_>, thread: Uuid, turn: Uuid, change: &ThreadChange) -> Result<()> {
    let body = serde_json::to_string(change)?;
    let seq: i64 = tx
        .query_row(
            "UPDATE threads SET seq=seq+1,bytes=bytes+?2 WHERE uid=?1 RETURNING seq",
            params![thread.to_string(), body.len() as i64 + EVENT_COST],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(ThreadError::Missing)?;
    tx.execute(
        "INSERT INTO thread_events VALUES(?1,?2,?3,?4)",
        params![thread.to_string(), seq, turn.to_string(), body],
    )?;
    Ok(())
}

fn open_item(
    tx: &Transaction<'_>,
    thread: Uuid,
    turn: Uuid,
    item: String,
    kind: ItemKind,
    of: Option<String>,
) -> Result<()> {
    valid_item(&item)?;
    of.as_deref().map(valid_item).transpose()?;
    let kind_name = serde_json::to_string(&kind)?;
    let new = tx.execute(
        "INSERT INTO thread_items VALUES(?1,?2,?3,?4,'open') ON CONFLICT DO NOTHING",
        params![thread.to_string(), turn.to_string(), item, kind_name],
    )?;
    if new != 1 {
        return Err(ThreadError::Invalid);
    }
    append(
        tx,
        thread,
        turn,
        &ThreadChange::ItemOpened { item, kind, of },
    )
}

fn write_text(
    tx: &Transaction<'_>,
    thread: Uuid,
    turn: Uuid,
    item: &str,
    text: &str,
) -> Result<()> {
    let key = params![thread.to_string(), turn.to_string(), item];
    let kind: String = tx
        .query_row(
            "SELECT kind FROM thread_items
             WHERE thread_uid=?1 AND turn_uid=?2 AND item=?3 AND state='open'",
            key,
            |r| r.get(0),
        )
        .optional()?
        .ok_or(ThreadError::Invalid)?;
    let (head, omitted, tail) = match serde_json::from_str(&kind)? {
        ItemKind::ToolResult => {
            tx.execute(
                "UPDATE thread_items SET state='full'
                 WHERE thread_uid=?1 AND turn_uid=?2 AND item=?3",
                key,
            )?;
            clip(text)
        }
        _ => (text, 0, ""),
    };
    let save = |part: &str| {
        chunks(part, MAX_EVENT_TEXT).try_for_each(|text| {
            let (item, text) = (item.into(), text.into());
            append(tx, thread, turn, &ThreadChange::ItemText { item, text })
        })
    };
    save(head)?;
    if omitted > 0 {
        let item = item.into();
        let bytes = omitted;
        append(tx, thread, turn, &ThreadChange::ItemOmitted { item, bytes })?;
    }
    save(tail)
}

fn close_item(
    tx: &Transaction<'_>,
    thread: Uuid,
    turn: Uuid,
    item: String,
    ending: Ending,
) -> Result<()> {
    let closed = tx.execute(
        "UPDATE thread_items SET state='closed'
         WHERE thread_uid=?1 AND turn_uid=?2 AND item=?3 AND state<>'closed'",
        params![thread.to_string(), turn.to_string(), item],
    )?;
    if closed != 1 {
        return Err(ThreadError::Invalid);
    }
    append(tx, thread, turn, &ThreadChange::ItemClosed { item, ending })
}

fn active_turn(db: &Connection, thread: Uuid) -> Result<Option<Uuid>> {
    let uid: Option<String> = db
        .query_row(
            "SELECT uid FROM resources WHERE kind='Turn' AND phase='working' AND target=?1
             AND json_extract(spec,'$.poimen_thread')='v1'",
            [thread.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    uid.map(|u| u.parse().map_err(|_| ThreadError::Invalid))
        .transpose()
}

fn end_turn(
    tx: &Transaction<'_>,
    owner: &MachineId,
    thread: Uuid,
    turn: Uuid,
    ending: Ending,
) -> Result<()> {
    let open: Vec<String> = tx
        .prepare(
            "SELECT item FROM thread_items
             WHERE thread_uid=?1 AND turn_uid=?2 AND state<>'closed' ORDER BY rowid",
        )?
        .query_map(params![thread.to_string(), turn.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for item in open {
        close_item(tx, thread, turn, item, ending)?;
    }
    append(tx, thread, turn, &ThreadChange::TurnEnded { ending })?;
    let row = read_kind(tx, turn, "Turn")?;
    observe(tx, owner, &row, ending.as_str(), "turn_ended")?;
    let row = read_kind(tx, thread, "Thread")?;
    observe(tx, owner, &row, "idle", ending.as_str())
}

fn apply(
    tx: &Transaction<'_>,
    owner: &MachineId,
    thread: Uuid,
    events: Vec<AgentEvent>,
) -> Result<()> {
    for event in events {
        let turn = || active_turn(tx, thread)?.ok_or(ThreadError::Invalid);
        match event {
            AgentEvent::ProviderSession(id) => {
                valid_item(&id)?;
                tx.execute(
                    "UPDATE thread_attempts SET provider_session=?2
                         WHERE thread_uid=?1 AND ended=0",
                    params![thread.to_string(), id],
                )?;
            }
            AgentEvent::Open { item, kind, of } => open_item(tx, thread, turn()?, item, kind, of)?,
            AgentEvent::Text { item, text } => write_text(tx, thread, turn()?, &item, &text)?,
            AgentEvent::Close { item, ending } => close_item(tx, thread, turn()?, item, ending)?,
            AgentEvent::EndTurn(ending) => end_turn(tx, owner, thread, turn()?, ending)?,
        }
    }
    Ok(())
}

fn purge(tx: &Transaction<'_>, owner: &MachineId, row: &Resource) -> Result<()> {
    let row = change(tx, owner, row, Mutation::RequestDeletion)?;
    change(tx, owner, &row, Mutation::Delete).map(|_| ())
}

impl Store {
    fn thread_tx(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    /// The caller chooses `uid`, so a repeated request finds the same thread.
    pub fn create_thread(
        &mut self,
        owner: &MachineId,
        workspace: WorkspaceId,
        uid: Uuid,
        title: &str,
        cwd: &Path,
    ) -> Result<ThreadRecord> {
        if !valid_title(title) || !cwd.is_absolute() {
            return Err(ThreadError::Invalid);
        }
        match self.thread(uid) {
            Err(ThreadError::Missing) => {}
            Ok(old) if old.resource.workspace == workspace.to_string() && old.cwd == cwd => {
                return Ok(old);
            }
            Ok(_) => return Err(ThreadError::Conflict),
            Err(e) => return Err(e),
        }
        let tx = self.thread_tx()?;
        let row = resource(uid, "Thread", owner, workspace, None, "idle")?;
        resources::insert(&tx, &row)?;
        tx.execute(
            "INSERT INTO threads VALUES(?1,?2,?3,?4,0,0)",
            params![
                uid.to_string(),
                title,
                cwd.as_os_str().as_bytes(),
                now_ms() as i64
            ],
        )?;
        tx.commit()?;
        self.thread(uid)
    }

    pub fn thread(&self, uid: Uuid) -> Result<ThreadRecord> {
        let resource = read_kind(&self.conn, uid, "Thread")?;
        self.conn
            .query_row(
                "SELECT title,cwd,created_at_ms,seq,bytes FROM threads WHERE uid=?1",
                [uid.to_string()],
                |r| {
                    Ok(ThreadRecord {
                        resource,
                        title: r.get(0)?,
                        cwd: OsStr::from_bytes(&r.get::<_, Vec<u8>>(1)?).into(),
                        created_at_ms: r.get(2)?,
                        seq: r.get(3)?,
                        bytes: r.get(4)?,
                    })
                },
            )
            .optional()?
            .ok_or(ThreadError::Missing)
    }

    /// Newest first, from the one before `before`.
    pub fn threads(
        &self,
        workspace: Option<&str>,
        before: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<ThreadRecord>> {
        let uids: Vec<String> = self
            .conn
            .prepare(
                "SELECT t.uid FROM threads t JOIN resources r ON r.uid=t.uid
                 WHERE (?1 IS NULL OR r.workspace=?1) AND (?2 IS NULL OR t.uid<?2)
                 ORDER BY t.uid DESC LIMIT ?3",
            )?
            .query_map(
                params![workspace, before.map(|u| u.to_string()), limit as i64],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        uids.iter()
            .map(|uid| self.thread(uid.parse().map_err(|_| ThreadError::Invalid)?))
            .collect()
    }

    /// Whoever watches the thread sees that it changed, but not the title.
    pub fn rename_thread(&mut self, owner: &MachineId, uid: Uuid, title: &str) -> Result<()> {
        if !valid_title(title) {
            return Err(ThreadError::Invalid);
        }
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, uid, "Thread")?;
        let changed = tx.execute(
            "UPDATE threads SET title=?2 WHERE uid=?1 AND title<>?2",
            params![uid.to_string(), title],
        )?;
        if changed == 1 {
            observe(&tx, owner, &row, &row.status.phase, &row.status.reason)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Bytes that every thread takes together.
    pub fn threads_usage(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT coalesce(sum(bytes),0) FROM threads", [], |r| {
                r.get(0)
            })?)
    }

    /// Start a turn with the user's message. Once started, a turn can finish
    /// even if it goes over `quota`.
    pub fn begin_turn(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        turn: Uuid,
        message: &str,
        quota: u64,
    ) -> Result<()> {
        if self.threads_usage()? >= quota {
            return Err(ThreadError::QuotaExceeded);
        }
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, thread, "Thread")?;
        if active_turn(&tx, thread)?.is_some() {
            return Err(ThreadError::Conflict);
        }
        let workspace = row.workspace.parse().map_err(|_| ThreadError::Invalid)?;
        let new = resource(turn, "Turn", owner, workspace, Some(thread), "working")?;
        resources::insert(&tx, &new)?;
        append(&tx, thread, turn, &ThreadChange::TurnStarted)?;
        let item = "user";
        open_item(&tx, thread, turn, item.into(), ItemKind::UserMessage, None)?;
        write_text(&tx, thread, turn, item, message)?;
        close_item(&tx, thread, turn, item.into(), Ending::Done)?;
        observe(&tx, owner, &row, "working", "turn_started")?;
        tx.commit()?;
        Ok(())
    }

    /// One agent process serves a thread at a time.
    pub fn open_thread_attempt(&mut self, thread: Uuid, session: SessionId) -> Result<Uuid> {
        let tx = self.thread_tx()?;
        read_kind(&tx, thread, "Thread")?;
        let uid = Uuid::now_v7();
        let new = tx.execute(
            "INSERT INTO thread_attempts VALUES(?1,?2,?3,NULL,0,0) ON CONFLICT DO NOTHING",
            params![uid.to_string(), thread.to_string(), session.to_string()],
        )?;
        if new != 1 {
            return Err(ThreadError::Conflict);
        }
        tx.commit()?;
        Ok(uid)
    }

    pub fn thread_attempt(&self, uid: Uuid) -> Result<ThreadAttempt> {
        self.conn
            .query_row(
                "SELECT thread_uid,session_id,provider_session,processed,ended
                 FROM thread_attempts WHERE uid=?1",
                [uid.to_string()],
                |r| {
                    Ok(ThreadAttempt {
                        thread: r.get::<_, String>(0)?.parse().unwrap_or_default(),
                        session: r.get(1)?,
                        provider_session: r.get(2)?,
                        processed: r.get(3)?,
                        ended: r.get(4)?,
                    })
                },
            )
            .optional()?
            .ok_or(ThreadError::Missing)
    }

    /// Threads whose turn or agent process did not end, with its session.
    pub fn unfinished_threads(&self) -> Result<Vec<(Uuid, Option<SessionId>)>> {
        let rows: Vec<(String, Option<String>)> = self
            .conn
            .prepare(
                "SELECT t.uid,a.session_id FROM threads t
                 LEFT JOIN thread_attempts a ON a.thread_uid=t.uid AND a.ended=0
                 WHERE a.uid IS NOT NULL OR EXISTS(
                     SELECT 1 FROM resources WHERE kind='Turn' AND phase='working' AND target=t.uid
                     AND json_extract(spec,'$.poimen_thread')='v1')",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(thread, session)| {
                let session = session.map(|s| s.parse()).transpose();
                Ok((
                    thread.parse().map_err(|_| ThreadError::Invalid)?,
                    session.map_err(|_| ThreadError::Invalid)?,
                ))
            })
            .collect()
    }

    /// The agent process of the thread is gone, or never started. A turn that it
    /// left unfinished gets `why` and fails.
    pub fn interrupt_thread(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        why: Vec<AgentEvent>,
    ) -> Result<()> {
        let tx = self.thread_tx()?;
        if active_turn(&tx, thread)?.is_some() {
            apply(&tx, owner, thread, why)?;
        }
        if let Some(turn) = active_turn(&tx, thread)? {
            end_turn(&tx, owner, thread, turn, Ending::Failed)?;
        }
        tx.execute(
            "UPDATE thread_attempts SET ended=1 WHERE thread_uid=?1",
            [thread.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Apply one frame of the holder, with its number, in a single transaction.
    /// `false` means that it was applied before. After an error nothing changed,
    /// and only `Gap` is solved by sending another frame. A frame that says
    /// nothing still has to come, with no events.
    pub fn apply_agent_frame(
        &mut self,
        owner: &MachineId,
        attempt: Uuid,
        seq: u64,
        events: Vec<AgentEvent>,
    ) -> Result<bool> {
        let state = self.thread_attempt(attempt)?;
        if seq <= state.processed {
            return Ok(false);
        }
        if state.ended {
            return Err(ThreadError::Conflict);
        }
        let expected = state.processed + 1;
        if seq != expected {
            return Err(ThreadError::Gap { expected });
        }
        let thread = state.thread;
        let tx = self.thread_tx()?;
        apply(&tx, owner, thread, events)?;
        tx.execute(
            "UPDATE thread_attempts SET processed=?2 WHERE uid=?1",
            params![attempt.to_string(), seq as i64],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The events after `after`, as many as fit one frame.
    pub fn thread_events(&self, thread: Uuid, after: u64) -> Result<Vec<ThreadEvent>> {
        if after > self.thread(thread)?.seq {
            return Err(ThreadError::CursorExpired);
        }
        let mut query = self.conn.prepare_cached(
            "SELECT seq,turn_uid,change FROM thread_events
             WHERE thread_uid=?1 AND seq>?2 ORDER BY seq",
        )?;
        let mut rows = query.query(params![thread.to_string(), after as i64])?;
        let mut events = Vec::new();
        // The reply also names the thread and its last event.
        let mut room = MAX_FRAME_LEN - ENVELOPE_BUDGET - 256;
        while let Some(row) = rows.next()? {
            let event = ThreadEvent {
                seq: row.get(0)?,
                turn: row
                    .get::<_, String>(1)?
                    .parse()
                    .map_err(|_| ThreadError::Invalid)?,
                change: serde_json::from_str(&row.get::<_, String>(2)?)?,
            };
            let size = serde_json::to_vec(&event)?.len() + 1;
            if size > room {
                break;
            }
            room -= size;
            events.push(event);
        }
        Ok(events)
    }

    /// Remove a thread and its text, also from the files. Only its UID stays.
    /// Repeat the call after an error: it finishes what the first one began.
    pub fn delete_thread(&mut self, owner: &MachineId, uid: Uuid) -> Result<()> {
        self.remove_thread(owner, uid)?;
        empty_wal(&self.conn).map_err(|_| ThreadError::Busy)
    }

    fn remove_thread(&mut self, owner: &MachineId, uid: Uuid) -> Result<()> {
        let key = uid.to_string();
        let tx = self.thread_tx()?;
        let row = match read_kind(&tx, uid, "Thread") {
            Ok(row) => row,
            Err(e) => {
                let retired: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM retired_resources WHERE uid=?1)",
                    [&key],
                    |r| r.get(0),
                )?;
                return if retired { Ok(()) } else { Err(e) };
            }
        };
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_attempts WHERE thread_uid=?1 AND ended=0)",
            [&key],
            |r| r.get(0),
        )?;
        if live || active_turn(&tx, uid)?.is_some() {
            return Err(ThreadError::Conflict);
        }
        let turns: Vec<String> = tx
            .prepare(
                "SELECT document FROM resources WHERE kind='Turn' AND target=?1
                 AND json_extract(spec,'$.poimen_thread')='v1'",
            )?
            .query_map([&key], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for turn in turns {
            purge(&tx, owner, &serde_json::from_str(&turn)?)?;
        }
        purge(&tx, owner, &row)?;
        tx.execute("DELETE FROM threads WHERE uid=?1", [&key])?;
        tx.commit()?;
        Ok(())
    }
}

/// Copy the write-ahead log into the database and empty it. A deletion is only
/// complete once the log no longer holds the old pages.
pub(super) fn empty_wal(db: &Connection) -> io::Result<()> {
    let busy: bool = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .map_err(db_err)?;
    if busy {
        return Err(io::Error::other("the state database is being read"));
    }
    Ok(())
}
