//! Conversations. The thread and its turns are resources without any text. The
//! title, the folder and the content live here, in tables that the event log
//! never copies, because nothing can be removed from that log.
use super::{ResourceError, Store, db_err, now_ms, resources};
use poimen_domain::{
    resource::{Mutation, Rejection, Resource, Spec, Status},
    session::SessionId,
    thread::{
        AgentEvent, Ask, ChoiceKind, Ending, ItemKind, MAX_EVENT_TEXT, MAX_ITEM_NAME,
        MAX_THREAD_TITLE, STEER_ITEM, THREAD_MARK, ThreadChange, ThreadEvent, Usage, chunks, clip,
        fills,
    },
    topology::{MachineId, WorkspaceId},
};
use poimen_protocol::v2::threads::{
    PermissionMode, QueuedMessage, RequestAnswer, RequestDecision, SentMessage, ThreadLimit,
    ThreadQueue, ThreadRequest, ThreadRequests, ThreadUsage, TurnCheckpoint, TurnUsage, UsageTotal,
};
use poimen_protocol::{MAX_FRAME_LEN, v2::ENVELOPE_BUDGET};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

// `bytes` counts what the thread takes from the quota. An attempt is one agent
// process, and `processed` is the last frame of its holder that was applied.
// A message keeps its row until the thread is deleted, so that its request can
// be repeated. `digest` is of the text it was sent with, `text` only waits here.
// A connection is what a new daemon needs to go on with the agent. It is gone
// once the agent is being stopped. A decision also keeps the `digest` of the
// answer, the tool `of` its request and its `delivery`: `sent`, `confirmed` or
// `lost`.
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
    CREATE TABLE IF NOT EXISTS thread_connections (
        attempt_uid TEXT PRIMARY KEY REFERENCES thread_attempts(uid) ON DELETE CASCADE,
        state TEXT NOT NULL
    ) STRICT;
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
    CREATE UNIQUE INDEX IF NOT EXISTS one_unfinished_turn ON resources(target)
        WHERE kind='Turn' AND phase IN ('working','cancel_pending')
        AND json_extract(spec,'$.poimen_thread')='v1';
    DROP INDEX IF EXISTS one_active_turn;
    CREATE TABLE IF NOT EXISTS thread_queues (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        vendor TEXT NOT NULL, paused INTEGER NOT NULL CHECK(paused IN (0,1)),
        version INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_accounts (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        provider TEXT NOT NULL, account TEXT NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_modes (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        role TEXT, mode TEXT
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_messages (
        uid TEXT PRIMARY KEY, thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        place INTEGER NOT NULL, digest TEXT NOT NULL, version INTEGER NOT NULL, text TEXT,
        state TEXT NOT NULL CHECK(state IN ('queued','started','removed','steered'))
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_requests (
        place INTEGER PRIMARY KEY AUTOINCREMENT, uid TEXT NOT NULL UNIQUE,
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL, item TEXT NOT NULL, ask TEXT NOT NULL,
        asked_at_ms INTEGER NOT NULL, decision TEXT,
        state TEXT NOT NULL CHECK(state IN ('pending','answered','cancelled'))
    ) STRICT;
    CREATE UNIQUE INDEX IF NOT EXISTS thread_request_item
        ON thread_requests(thread_uid,turn_uid,item);
    CREATE UNIQUE INDEX IF NOT EXISTS thread_message_place ON thread_messages(thread_uid,place);
    CREATE TABLE IF NOT EXISTS thread_backups (
        id TEXT PRIMARY KEY, thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        commit_id TEXT NOT NULL, paths TEXT NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_checkpoints (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL, edge TEXT NOT NULL CHECK(edge IN ('start','end')),
        state TEXT NOT NULL CHECK(state IN ('saved','failed','skipped','none')),
        refname TEXT, commit_id TEXT, detail TEXT, at_ms INTEGER NOT NULL,
        PRIMARY KEY(thread_uid,turn_uid,edge)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_handoffs (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL UNIQUE, vendor TEXT NOT NULL, confirmation TEXT NOT NULL,
        first_seq INTEGER NOT NULL, previous_attempt TEXT,
        PRIMARY KEY(thread_uid,first_seq)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS flow_chat_limits (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        run_uid TEXT NOT NULL, model TEXT NOT NULL, max_turns INTEGER NOT NULL CHECK(max_turns>0),
        stream_buffer_bytes INTEGER NOT NULL CHECK(stream_buffer_bytes>0),
        admitted INTEGER NOT NULL DEFAULT 0 CHECK(admitted>=0 AND admitted<=max_turns)
    ) STRICT;
    CREATE TABLE IF NOT EXISTS flow_chat_grants (
        thread_uid TEXT PRIMARY KEY REFERENCES flow_chat_limits(thread_uid) ON DELETE CASCADE,
        ceiling TEXT NOT NULL CHECK(ceiling IN ('deny','ask','edit','full'))
    ) STRICT;
    CREATE INDEX IF NOT EXISTS live_agent_session ON thread_attempts(session_id) WHERE ended=0;
    CREATE TABLE IF NOT EXISTS thread_limits (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL, resets_at_ms INTEGER, seen_at_ms INTEGER NOT NULL,
        message TEXT,
        state TEXT NOT NULL CHECK(state IN ('waiting','scheduled','done','cancelled'))
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_forks (
        thread_uid TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        source_thread TEXT NOT NULL, source_turn TEXT, provider_session TEXT
    ) STRICT;
    CREATE TABLE IF NOT EXISTS thread_usage (
        thread_uid TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        turn_uid TEXT NOT NULL, attempt_uid TEXT, vendor TEXT, usage TEXT NOT NULL,
        PRIMARY KEY(thread_uid,turn_uid)
    ) STRICT;
";
/// What a row costs besides its text, so that many tiny events also count.
const EVENT_COST: i64 = 160;
const MAX_QUEUED: i64 = 50;
const WORKING: &str = "working";
const CANCEL_PENDING: &str = "cancel_pending";

#[derive(Debug)]
pub enum ThreadError {
    Missing,
    /// Another turn or agent process is active, the UID is taken, or what the
    /// caller saw has changed.
    Conflict,
    /// The first message of a thread chooses who answers.
    VendorRequired,
    QueueFull,
    FlowTurnLimit,
    AboveFlowCeiling,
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
    /// The agent did not offer that option.
    InvalidOption,
    /// It is for another kind of request, or does not fill in the form.
    InvalidAnswer,
    /// Someone else answered first.
    Answered(RequestDecision),
    Resource(ResourceError),
}

impl ThreadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::AboveFlowCeiling => "mode_above_ceiling",
            Self::Missing => "not_found",
            Self::Conflict | Self::Answered(_) => "conflict",
            Self::InvalidOption => "invalid_option",
            Self::InvalidAnswer => "invalid_answer",
            Self::VendorRequired => "vendor_required",
            Self::QueueFull => "queue_full",
            Self::FlowTurnLimit => "flow_turn_limit",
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
    /// Selected by the first message or the latest confirmed handoff.
    pub vendor: Option<String>,
    pub queued: u32,
    pub paused: bool,
    /// Whether an agent process serves it.
    pub agent: bool,
    /// How many requests of the agent wait for an answer.
    pub requests: u32,
    pub role: Option<String>,
    pub mode: Option<PermissionMode>,
    pub flow_ceiling: Option<PermissionMode>,
    pub origin: Option<ThreadOrigin>,
    /// Its last usage limit, while it waits or is scheduled (P69).
    pub limit: Option<ThreadLimit>,
    /// The provider and id of the account its agent runs with (#474).
    pub account: Option<(String, String)>,
}

/// Where a forked thread comes from (P66).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadOrigin {
    pub thread: Uuid,
    /// The last turn it copies. `None`: all of them.
    pub turn: Option<Uuid>,
    /// The provider session to fork natively, when the fork starts at its end.
    pub provider_session: Option<String>,
}

/// How the next agent process of a thread should begin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Continuation {
    /// Go on with this provider session of the thread itself.
    pub resume: Option<String>,
    /// Or copy this one, for the first process of a fork.
    pub fork: Option<String>,
    /// What the agent reads instead when it cannot do either.
    pub summary: Option<String>,
}

/// The most a summary takes; it keeps the end of the conversation.
const MAX_SUMMARY: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadAttempt {
    pub thread: Uuid,
    pub session: String,
    pub provider_session: Option<String>,
    pub processed: u64,
    pub ended: bool,
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

fn message_digest(text: &str, ids: &[Uuid]) -> String {
    if ids.is_empty() {
        return digest(text);
    }
    let mut hash = Sha256::new().chain_update(Sha256::digest(text));
    for id in ids {
        hash.update(id.as_bytes());
    }
    format!("attached:{:x}", hash.finalize())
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

/// Whether the agent got the answers that it had not confirmed. An answer keeps
/// it next to its decision. `of` is one tool, or everything in the turn.
fn delivered(
    tx: &Transaction<'_>,
    thread: Uuid,
    turn: Uuid,
    of: Option<&str>,
    delivery: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE thread_requests SET decision=json_set(decision,'$.delivery',?4)
         WHERE thread_uid=?1 AND turn_uid=?2 AND json_extract(decision,'$.delivery')='sent'
         AND (?3 IS NULL OR json_extract(decision,'$.of')=?3)",
        params![thread.to_string(), turn.to_string(), of, delivery],
    )?;
    Ok(())
}

fn close_item(
    tx: &Transaction<'_>,
    thread: Uuid,
    turn: Uuid,
    item: String,
    mut ending: Ending,
) -> Result<()> {
    // Whatever closes a request before its answer, it cannot be approved later.
    let cancelled = tx.execute(
        "UPDATE thread_requests SET state='cancelled'
         WHERE thread_uid=?1 AND turn_uid=?2 AND item=?3 AND state='pending'",
        params![thread.to_string(), turn.to_string(), item],
    )?;
    if cancelled == 1 {
        ending = Ending::Cancelled;
    }
    // Answered or cancelled, nobody needs to look at it any more.
    match read_kind(tx, attention_uid(thread, turn, &item), ATTENTION) {
        Ok(row) => {
            let owner = MachineId::parse(&row.owner_machine).map_err(|_| ThreadError::Invalid)?;
            purge(tx, &owner, &row)?;
        }
        Err(ThreadError::Missing) => {}
        Err(e) => return Err(e),
    }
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
            "SELECT uid FROM resources
             WHERE kind='Turn' AND phase IN ('working','cancel_pending') AND target=?1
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
    // What waits was written for a turn that ended well.
    if ending != Ending::Done || row.status.phase == CANCEL_PENDING {
        pause(tx, thread)?;
    }
    observe(tx, owner, &row, ending.as_str(), "turn_ended")?;
    if ending != Ending::Cancelled {
        raise(tx, owner, thread, turn, "end", ending.as_str(), None)?;
    }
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
            AgentEvent::Close { item, ending } => {
                // Other text can be older than the answer. The end of the tool is not.
                delivered(tx, thread, turn()?, Some(&item), "confirmed")?;
                close_item(tx, thread, turn()?, item, ending)?
            }
            AgentEvent::Ask { item, of, ask } => {
                let turn = turn()?;
                open_item(tx, thread, turn, item.clone(), ItemKind::Request, of)?;
                write_text(tx, thread, turn, &item, ask.title())?;
                let body = serde_json::to_string(&ask)?;
                weigh(tx, thread, body.len() as i64 + EVENT_COST)?;
                let request = Uuid::now_v7();
                let reason = match ask {
                    Ask::Permission { .. } => "permission",
                    Ask::Question { .. } => "question",
                };
                raise(tx, owner, thread, turn, &item, reason, Some(request))?;
                tx.execute(
                    "INSERT INTO thread_requests(uid,thread_uid,turn_uid,item,ask,asked_at_ms,state)
                     VALUES(?1,?2,?3,?4,?5,?6,'pending')",
                    params![
                        request.to_string(),
                        thread.to_string(),
                        turn.to_string(),
                        item,
                        body,
                        now_ms() as i64
                    ],
                )?;
                touch(tx, owner, thread)?;
            }
            AgentEvent::Usage(usage) => record_usage(tx, thread, turn()?, &usage)?,
            AgentEvent::Limit { resets_at_ms } => {
                // The same turn told again keeps what was decided for it.
                tx.execute(
                    "INSERT INTO thread_limits VALUES(?1,?2,?3,?4,NULL,'waiting')
                     ON CONFLICT(thread_uid) DO UPDATE SET
                         resets_at_ms=excluded.resets_at_ms, seen_at_ms=excluded.seen_at_ms,
                         state=CASE WHEN turn_uid=excluded.turn_uid THEN state ELSE 'waiting' END,
                         message=CASE WHEN turn_uid=excluded.turn_uid THEN message ELSE NULL END,
                         turn_uid=excluded.turn_uid",
                    params![
                        thread.to_string(),
                        turn()?.to_string(),
                        resets_at_ms,
                        now_ms() as i64
                    ],
                )?;
            }
            AgentEvent::EndTurn(ending) => end_turn(tx, owner, thread, turn()?, ending)?,
        }
    }
    Ok(())
}

/// One row per turn. A field the provider reports again replaces the old one,
/// so a repeated or recovered event never counts twice.
fn record_usage(tx: &Transaction<'_>, thread: Uuid, turn: Uuid, usage: &Usage) -> Result<()> {
    let key = params![thread.to_string(), turn.to_string()];
    let old: Option<String> = tx
        .query_row(
            "SELECT usage FROM thread_usage WHERE thread_uid=?1 AND turn_uid=?2",
            key,
            |r| r.get(0),
        )
        .optional()?;
    let mut merged = match old {
        Some(text) => serde_json::from_str(&text)?,
        None => serde_json::Map::new(),
    };
    // Absent fields are not serialized, so only what it reports now replaces.
    if let serde_json::Value::Object(new) = serde_json::to_value(usage)? {
        merged.extend(new);
    }
    tx.execute(
        "INSERT INTO thread_usage(thread_uid,turn_uid,attempt_uid,vendor,usage)
         VALUES(?1,?2,
             (SELECT uid FROM thread_attempts WHERE thread_uid=?1 AND ended=0),
             (SELECT vendor FROM thread_queues WHERE thread_uid=?1),?3)
         ON CONFLICT(thread_uid,turn_uid) DO UPDATE SET usage=excluded.usage,
         attempt_uid=coalesce(thread_usage.attempt_uid,excluded.attempt_uid)",
        params![
            thread.to_string(),
            turn.to_string(),
            serde_json::to_string(&merged)?
        ],
    )?;
    Ok(())
}

/// Turns shown one by one in a usage reply. The totals count all of them.
// ponytail: a fixed window that fits one frame; page with `after` if threads grow longer.
const USAGE_TURNS: usize = 100;

/// The cost grouping key, the vendor and the usage of one turn.
type UsageRow = (Option<String>, Option<String>, Usage);

/// Add up the turns of one vendor, account and model (see `UsageTotal`).
fn usage_totals(rows: &[UsageRow]) -> Vec<UsageTotal> {
    type Key = (Option<String>, Option<String>, Option<String>);
    let mut groups: Vec<(Key, Vec<&UsageRow>)> = Vec::new();
    for row in rows {
        let key = (row.1.clone(), row.2.account.clone(), row.2.model.clone());
        match groups.iter_mut().find(|g| g.0 == key) {
            Some(group) => group.1.push(row),
            None => groups.push((key, vec![row])),
        }
    }
    groups
        .into_iter()
        .map(|((vendor, account, model), turns)| {
            let sum =
                |f: fn(&Usage) -> Option<u64>| turns.iter().map(|t| f(&t.2)).sum::<Option<u64>>();
            // The cost is of the whole provider session: keep the last one of each.
            let mut last: Vec<(&Option<String>, &str, &Option<String>)> = Vec::new();
            for t in turns.iter().filter(|t| t.2.session_cost.is_some()) {
                let cost = t.2.session_cost.as_deref().unwrap_or_default();
                match last.iter_mut().find(|l| l.0 == &t.0) {
                    Some(l) => *l = (&t.0, cost, &t.2.currency),
                    None => last.push((&t.0, cost, &t.2.currency)),
                }
            }
            let currency = last.first().and_then(|l| l.2.clone());
            let one_currency = last.iter().all(|l| *l.2 == currency);
            let cost = (!last.is_empty() && one_currency)
                .then(|| {
                    last.iter()
                        .map(|l| l.1.parse::<f64>().ok())
                        .sum::<Option<f64>>()
                })
                .flatten()
                .map(|c| {
                    let text = format!("{c:.6}");
                    text.trim_end_matches('0').trim_end_matches('.').to_string()
                });
            UsageTotal {
                vendor,
                turns: turns.len() as u64,
                usage: Usage {
                    account,
                    model,
                    input_tokens: sum(|u| u.input_tokens),
                    output_tokens: sum(|u| u.output_tokens),
                    cached_read_tokens: sum(|u| u.cached_read_tokens),
                    cached_write_tokens: sum(|u| u.cached_write_tokens),
                    thought_tokens: sum(|u| u.thought_tokens),
                    total_tokens: sum(|u| u.total_tokens),
                    currency: cost.as_ref().and(currency),
                    session_cost: cost,
                    ..Usage::default()
                },
            }
        })
        .collect()
}

/// Does nothing without waiting messages, so it never stops a later one.
fn pause(tx: &Transaction<'_>, thread: Uuid) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE thread_queues SET paused=1,version=version+1
         WHERE thread_uid=?1 AND paused=0 AND EXISTS(
             SELECT 1 FROM thread_messages WHERE thread_uid=?1 AND state='queued')",
        [thread.to_string()],
    )? == 1)
}

/// After every change of the waiting messages. An empty queue is not paused.
fn queue_changed(tx: &Transaction<'_>, thread: Uuid) -> Result<()> {
    tx.execute(
        "UPDATE thread_queues SET version=version+1,paused=paused AND EXISTS(
             SELECT 1 FROM thread_messages WHERE thread_uid=?1 AND state='queued')
         WHERE thread_uid=?1",
        [thread.to_string()],
    )?;
    Ok(())
}

/// Whoever watches the thread sees that something changed.
fn touch(tx: &Transaction<'_>, owner: &MachineId, thread: Uuid) -> Result<()> {
    let row = read_kind(tx, thread, "Thread")?;
    observe(tx, owner, &row, &row.status.phase, &row.status.reason)
}

fn weigh(tx: &Transaction<'_>, thread: Uuid, bytes: i64) -> Result<()> {
    tx.execute(
        "UPDATE threads SET bytes=bytes+?2 WHERE uid=?1",
        params![thread.to_string(), bytes],
    )?;
    Ok(())
}

fn queued(db: &Connection, thread: Uuid) -> Result<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM thread_messages WHERE thread_uid=?1 AND state='queued'",
        [thread.to_string()],
        |r| r.get(0),
    )?)
}

fn usage(db: &Connection) -> Result<u64> {
    let sql = "SELECT coalesce(sum(bytes),0) FROM threads";
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

struct Message {
    place: i64,
    digest: String,
    version: u64,
    text: Option<String>,
    state: String,
}

fn message(db: &Connection, thread: Uuid, uid: Uuid) -> Result<Option<Message>> {
    Ok(db
        .query_row(
            "SELECT place,digest,version,text,state FROM thread_messages
             WHERE thread_uid=?1 AND uid=?2",
            params![thread.to_string(), uid.to_string()],
            |r| {
                Ok(Message {
                    place: r.get(0)?,
                    digest: r.get(1)?,
                    version: r.get(2)?,
                    text: r.get(3)?,
                    state: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// The daemon puts the turn in it, so it only matches the same correction.
fn steer_digest(turn: Uuid, text: &str) -> String {
    digest(&format!("{STEER_ITEM}{turn}:{text}"))
}

/// How a correction ended is only in the events of its turn.
fn steered(db: &Connection, thread: Uuid, uid: Uuid) -> Result<String> {
    let item = format!("{STEER_ITEM}{uid}");
    let ending: Option<String> = db
        .query_row(
            "SELECT json_extract(change,'$.ending') FROM thread_events
             WHERE thread_uid=?1 AND json_extract(change,'$.op')='item_closed'
             AND json_extract(change,'$.item')=?2",
            params![thread.to_string(), item],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match ending.as_deref() {
        None => "delivering".into(),
        Some("done") => "delivered".into(),
        Some(other) => other.into(),
    })
}

fn keep_connection(tx: &Transaction<'_>, attempt: &str, state: Option<&str>) -> Result<()> {
    match state {
        Some(state) => tx.execute(
            // Most frames change nothing, and then nothing is written.
            "INSERT INTO thread_connections VALUES(?1,?2)
             ON CONFLICT(attempt_uid) DO UPDATE SET state=excluded.state
             WHERE state<>excluded.state",
            [attempt, state],
        )?,
        None => tx.execute(
            "DELETE FROM thread_connections WHERE attempt_uid=?1",
            [attempt],
        )?,
    };
    Ok(())
}

/// The agent process that serves the thread now.
fn live_attempt(db: &Connection, thread: Uuid) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT uid FROM thread_attempts WHERE thread_uid=?1 AND ended=0",
            [thread.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}

/// The option that the agent gets for `answer`, and how its item ends.
fn choose(ask: &Ask, answer: &RequestAnswer) -> Result<(Option<String>, Ending)> {
    let options = match (ask, answer) {
        (Ask::Permission { options, .. }, _) => options,
        (Ask::Question { schema, .. }, RequestAnswer::Form { content })
            if fills(schema, content) =>
        {
            return Ok((None, Ending::Done));
        }
        (Ask::Question { .. }, RequestAnswer::Reject) => return Ok((None, Ending::Failed)),
        _ => return Err(ThreadError::InvalidAnswer),
    };
    let found = match answer {
        RequestAnswer::Form { .. } => return Err(ThreadError::InvalidAnswer),
        RequestAnswer::Option { id } => {
            let found = options.iter().find(|o| o.id == *id);
            Some(found.ok_or(ThreadError::InvalidOption)?)
        }
        RequestAnswer::Reject => options.iter().find(|o| o.kind == ChoiceKind::RejectOnce),
    };
    let ending = match found {
        Some(option) if option.kind.allows() => Ending::Done,
        _ => Ending::Failed,
    };
    Ok((found.map(|o| o.id.clone()), ending))
}

const REQUEST: &str = "SELECT place,uid,thread_uid,turn_uid,item,asked_at_ms,
    iif(json_extract(decision,'$.delivery')='lost','unconfirmed',state),ask,decision
    FROM thread_requests";

fn request(row: &rusqlite::Row<'_>) -> Result<ThreadRequest> {
    let uid = |n| -> Result<Uuid> {
        let text: String = row.get(n)?;
        text.parse().map_err(|_| ThreadError::Invalid)
    };
    let decision: Option<String> = row.get(8)?;
    Ok(ThreadRequest {
        place: row.get(0)?,
        request: uid(1)?,
        thread: uid(2)?,
        turn: uid(3)?,
        item: row.get(4)?,
        asked_at_ms: row.get(5)?,
        state: row.get(6)?,
        ask: serde_json::from_str(&row.get::<_, String>(7)?)?,
        decision: decision.map(|d| serde_json::from_str(&d)).transpose()?,
    })
}

fn read_request(db: &Connection, thread: Uuid, uid: Uuid) -> Result<ThreadRequest> {
    let mut query = db.prepare_cached(&format!("{REQUEST} WHERE uid=?1 AND thread_uid=?2"))?;
    let mut rows = query.query([uid.to_string(), thread.to_string()])?;
    request(rows.next()?.ok_or(ThreadError::Missing)?)
}

/// It becomes a resource later or never. Either way nobody else can have it.
fn unused(tx: &Transaction<'_>, owner: &MachineId, row: &Resource, uid: Uuid) -> Result<()> {
    let workspace = row.workspace.parse().map_err(|_| ThreadError::Invalid)?;
    resource(uid, "Turn", owner, workspace, Some(row.uid), WORKING)?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM resources WHERE uid=?1)
             OR EXISTS(SELECT 1 FROM retired_resources WHERE uid=?1)
             OR EXISTS(SELECT 1 FROM thread_messages WHERE uid=?1)",
        [uid.to_string()],
        |r| r.get(0),
    )?;
    if taken {
        return Err(ThreadError::Conflict);
    }
    Ok(())
}

fn sent(db: &Connection, thread: Uuid, uid: Uuid) -> Result<SentMessage> {
    let found = message(db, thread, uid)?.ok_or(ThreadError::Missing)?;
    let state = match &*found.state {
        "steered" => steered(db, thread, uid)?,
        "started" => read_kind(db, uid, "Turn")?.status.phase,
        _ => found.state,
    };
    let ahead = match &*state {
        "queued" => db.query_row(
            "SELECT count(*) FROM thread_messages
             WHERE thread_uid=?1 AND state='queued' AND place<?2",
            params![thread.to_string(), found.place],
            |r| r.get(0),
        )?,
        _ => 0,
    };
    Ok(SentMessage {
        thread,
        message: uid,
        state,
        version: found.version,
        ahead,
    })
}

/// Take a waiting message out of the queue, and its text out of the row.
fn unqueue(tx: &Transaction<'_>, thread: Uuid, uid: Uuid, state: &str) -> Result<()> {
    let text = message(tx, thread, uid)?.and_then(|m| m.text);
    let text = text.ok_or(ThreadError::Invalid)?;
    tx.execute(
        "UPDATE thread_messages SET state=?2,text=NULL WHERE uid=?1",
        params![uid.to_string(), state],
    )?;
    if state == "removed" {
        tx.execute(
            "DELETE FROM thread_attachments WHERE thread_uid=?1 AND message_uid=?2",
            params![thread.to_string(), uid.to_string()],
        )?;
    }
    weigh(tx, thread, -(text.len() as i64 + EVENT_COST))
}

fn start(tx: &Transaction<'_>, owner: &MachineId, thread: Uuid, turn: Uuid) -> Result<String> {
    let text = message(tx, thread, turn)?.and_then(|m| m.text);
    let text = text.ok_or(ThreadError::Invalid)?;
    unqueue(tx, thread, turn, "started")?;
    queue_changed(tx, thread)?;
    let row = read_kind(tx, thread, "Thread")?;
    let workspace = row.workspace.parse().map_err(|_| ThreadError::Invalid)?;
    let new = resource(turn, "Turn", owner, workspace, Some(thread), WORKING)?;
    resources::insert(tx, &new)?;
    clear_thread(tx, owner, thread)?;
    append(tx, thread, turn, &ThreadChange::TurnStarted)?;
    // Retain the executing profile even when ACP reports no usage or identity.
    record_usage(tx, thread, turn, &Usage::default())?;
    let item = "user";
    open_item(tx, thread, turn, item.into(), ItemKind::UserMessage, None)?;
    write_text(tx, thread, turn, item, &text)?;
    close_item(tx, thread, turn, item.into(), Ending::Done)?;
    observe(tx, owner, &row, WORKING, "turn_started")?;
    Ok(text)
}

fn purge(tx: &Transaction<'_>, owner: &MachineId, row: &Resource) -> Result<()> {
    let row = change(tx, owner, row, Mutation::RequestDeletion)?;
    change(tx, owner, &row, Mutation::Delete).map(|_| ())
}

/// Resources of this kind tell every client that a thread needs someone (P62).
/// They carry identifiers only: the text stays in the thread, because nothing
/// leaves the resource journal once written.
pub const ATTENTION: &str = "Attention";

/// The same fact always names the same notice, so a replay cannot add a second
/// one, and a notice once removed cannot come back.
fn attention_uid(thread: Uuid, turn: Uuid, fact: &str) -> Uuid {
    let hash = Sha256::new()
        .chain_update(b"poimen-attention\0")
        .chain_update(thread.as_bytes())
        .chain_update(turn.as_bytes())
        .chain_update(fact.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    // Resources take version 7. Its time bits come from the hash here.
    uuid::Builder::from_bytes(bytes)
        .with_version(uuid::Version::SortRand)
        .with_variant(uuid::Variant::RFC4122)
        .into_uuid()
}

fn raise(
    tx: &Transaction<'_>,
    owner: &MachineId,
    thread: Uuid,
    turn: Uuid,
    fact: &str,
    reason: &str,
    request: Option<Uuid>,
) -> Result<()> {
    let workspace = read_kind(tx, thread, "Thread")?.workspace;
    let workspace = workspace.parse().map_err(|_| ThreadError::Invalid)?;
    let uid = attention_uid(thread, turn, fact);
    let mut row = resource(uid, ATTENTION, owner, workspace, Some(thread), "unread")?;
    row.spec.insert("turn".into(), json!(turn));
    row.spec.insert("reason".into(), json!(reason));
    if let Some(request) = request {
        row.spec.insert("request".into(), json!(request));
    }
    tx.execute(
        "INSERT INTO resources(uid,document) SELECT ?1,?2
         WHERE NOT EXISTS(SELECT 1 FROM retired_resources WHERE uid=?1)
         ON CONFLICT(uid) DO NOTHING",
        params![uid.to_string(), serde_json::to_string(&row)?],
    )?;
    Ok(())
}

/// What the thread was waiting for is over: it started again or is gone.
fn clear_thread(tx: &Transaction<'_>, owner: &MachineId, thread: Uuid) -> Result<()> {
    let rows: Vec<String> = tx
        .prepare(
            "SELECT document FROM resources WHERE kind=?1 AND target=?2
             AND json_extract(spec,'$.poimen_thread')='v1'",
        )?
        .query_map(params![ATTENTION, thread.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for row in rows {
        purge(tx, owner, &serde_json::from_str(&row)?)?;
    }
    Ok(())
}

impl Store {
    fn thread_tx(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    /// The caller chooses `uid`, so a repeated request finds the same thread.
    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &mut self,
        owner: &MachineId,
        workspace: WorkspaceId,
        uid: Uuid,
        title: &str,
        cwd: &Path,
        role: Option<&str>,
        mode: Option<PermissionMode>,
    ) -> Result<ThreadRecord> {
        self.create_thread_with_account(owner, workspace, uid, title, cwd, role, mode, None)
    }

    /// `account` is the provider and id that someone chose for it (#474).
    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_with_account(
        &mut self,
        owner: &MachineId,
        workspace: WorkspaceId,
        uid: Uuid,
        title: &str,
        cwd: &Path,
        role: Option<&str>,
        mode: Option<PermissionMode>,
        account: Option<(&str, &str)>,
    ) -> Result<ThreadRecord> {
        if !valid_title(title) || !cwd.is_absolute() {
            return Err(ThreadError::Invalid);
        }
        match self.thread(uid) {
            Err(ThreadError::Missing) => {}
            Ok(old)
                if old.resource.workspace == workspace.to_string()
                    && old.cwd == cwd
                    && old.role.as_deref() == role
                    && old.account.as_ref().map(|(p, a)| (p.as_str(), a.as_str())) == account =>
            {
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
        tx.execute(
            "INSERT INTO thread_modes VALUES(?1,?2,?3)",
            params![uid.to_string(), role, mode.map(PermissionMode::as_str)],
        )?;
        if let Some((provider, id)) = account {
            tx.execute(
                "INSERT INTO thread_accounts VALUES(?1,?2,?3)",
                params![uid.to_string(), provider, id],
            )?;
        }
        tx.commit()?;
        self.thread(uid)
    }

    pub fn thread(&self, uid: Uuid) -> Result<ThreadRecord> {
        let resource = read_kind(&self.conn, uid, "Thread")?;
        self.conn
            .query_row(
                "SELECT title,cwd,created_at_ms,seq,bytes,vendor,coalesce(paused,0),
                     (SELECT count(*) FROM thread_messages
                      WHERE thread_uid=threads.uid AND state='queued'),
                     EXISTS(SELECT 1 FROM thread_attempts WHERE thread_uid=threads.uid AND ended=0),
                     (SELECT count(*) FROM thread_requests
                      WHERE thread_uid=threads.uid AND state='pending'),
                     role,mode,a.provider,a.account,
                     CASE WHEN f.thread_uid IS NOT NULL THEN coalesce(g.ceiling,'deny') END
                 FROM threads LEFT JOIN thread_queues q ON q.thread_uid=uid
                 LEFT JOIN thread_modes m ON m.thread_uid=uid
                 LEFT JOIN thread_accounts a ON a.thread_uid=uid
                 LEFT JOIN flow_chat_limits f ON f.thread_uid=uid
                 LEFT JOIN flow_chat_grants g ON g.thread_uid=uid WHERE uid=?1",
                [uid.to_string()],
                |r| {
                    Ok(ThreadRecord {
                        resource,
                        title: r.get(0)?,
                        cwd: OsStr::from_bytes(&r.get::<_, Vec<u8>>(1)?).into(),
                        created_at_ms: r.get(2)?,
                        seq: r.get(3)?,
                        bytes: r.get(4)?,
                        vendor: r.get(5)?,
                        paused: r.get(6)?,
                        queued: r.get(7)?,
                        agent: r.get(8)?,
                        requests: r.get(9)?,
                        role: r.get(10)?,
                        // One that nobody here knows allows nothing.
                        mode: r
                            .get::<_, Option<String>>(11)?
                            .map(|m| PermissionMode::parse(&m).unwrap_or(PermissionMode::Deny)),
                        flow_ceiling: r
                            .get::<_, Option<String>>(14)?
                            .map(|v| PermissionMode::parse(&v).unwrap_or(PermissionMode::Deny)),
                        origin: None,
                        limit: None,
                        account: match (r.get(12)?, r.get(13)?) {
                            (Some(p), Some(a)) => Some((p, a)),
                            _ => None,
                        },
                    })
                },
            )
            .optional()?
            .ok_or(ThreadError::Missing)
            .and_then(|record| {
                let limit = self.thread_limit(uid)?;
                Ok(ThreadRecord {
                    origin: self.thread_origin(uid)?,
                    limit: limit.filter(|l| matches!(&*l.state, "waiting" | "scheduled")),
                    ..record
                })
            })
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

    /// The mode from the next turn on.
    pub fn set_thread_mode(
        &mut self,
        owner: &MachineId,
        uid: Uuid,
        mode: PermissionMode,
    ) -> Result<()> {
        let tx = self.thread_tx()?;
        read_kind(&tx, uid, "Thread")?;
        if reviewed_ceiling(&tx, uid)?.is_some_and(|pin| mode > pin) {
            return Err(ThreadError::AboveFlowCeiling);
        }
        let changed = tx.execute(
            "INSERT INTO thread_modes VALUES(?1,NULL,?2)
             ON CONFLICT(thread_uid) DO UPDATE SET mode=excluded.mode
             WHERE mode IS NOT excluded.mode",
            [&uid.to_string(), mode.as_str()],
        )?;
        if changed == 1 {
            touch(&tx, owner, uid)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Attach the reviewed run's immutable budgets before accepting its first message.
    pub fn bind_flow_chat(
        &mut self,
        thread: Uuid,
        run: Uuid,
        max_turns: u32,
        stream_buffer_bytes: u64,
        model: &str,
        ceiling: PermissionMode,
    ) -> Result<()> {
        if !poimen_domain::flow::model_id(model)
            || !(1..=4096).contains(&max_turns)
            || !(1024..=16 * 1024 * 1024).contains(&stream_buffer_bytes)
        {
            return Err(ThreadError::Invalid);
        }
        let tx = self.thread_tx()?;
        read_kind(&tx, thread, "Thread")?;
        let key = thread.to_string();
        let existing: Option<(String,u32,u64,String,String)> = tx.query_row(
            "SELECT run_uid,max_turns,stream_buffer_bytes,model,coalesce(ceiling,'deny')
             FROM flow_chat_limits LEFT JOIN flow_chat_grants USING(thread_uid) WHERE thread_uid=?1",
            [&key], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
        if let Some(pin) = existing {
            return if pin
                == (
                    run.to_string(),
                    max_turns,
                    stream_buffer_bytes,
                    model.to_owned(),
                    ceiling.as_str().to_owned(),
                ) {
                Ok(())
            } else {
                Err(ThreadError::Conflict)
            };
        }
        if tx.execute(
            "INSERT INTO flow_chat_limits(thread_uid,run_uid,max_turns,stream_buffer_bytes,model)
             SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(SELECT 1 FROM thread_messages WHERE thread_uid=?1)
               AND NOT EXISTS(SELECT 1 FROM thread_attempts WHERE thread_uid=?1)",
            params![key, run.to_string(), max_turns, stream_buffer_bytes, model],
        )? != 1
        {
            return Err(ThreadError::Conflict);
        }
        tx.execute(
            "INSERT INTO flow_chat_grants(thread_uid,ceiling) VALUES(?1,?2)",
            params![key, ceiling.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn flow_chat_model(&self, thread: Uuid) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT model FROM flow_chat_limits WHERE thread_uid=?1",
                [thread.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn flow_chat_buffer(&self, session: SessionId) -> Result<Option<u64>> {
        Ok(self.conn.query_row(
            "SELECT stream_buffer_bytes FROM thread_attempts JOIN flow_chat_limits USING(thread_uid)
             WHERE session_id=?1 AND ended=0", [session.to_string()], |r| r.get(0)).optional()?)
    }

    /// Bytes that every thread takes together.
    pub fn threads_usage(&self) -> Result<u64> {
        usage(&self.conn)
    }

    /// What became of a message, or `None` when the thread never got it. The
    /// same UID with another text is a conflict.
    pub fn sent_message(&self, thread: Uuid, uid: Uuid, text: &str) -> Result<Option<SentMessage>> {
        self.sent_with_files(thread, uid, text, &[])
    }

    pub(crate) fn sent_with_files(
        &self,
        thread: Uuid,
        uid: Uuid,
        text: &str,
        ids: &[Uuid],
    ) -> Result<Option<SentMessage>> {
        match message(&self.conn, thread, uid)? {
            None => Ok(None),
            Some(old) if old.digest == message_digest(text, ids) => {
                sent(&self.conn, thread, uid).map(Some)
            }
            Some(_) => Err(ThreadError::Conflict),
        }
    }

    /// Accept a message, whose UID will be the one of its turn. It starts now
    /// if the agent is `free` and nothing goes before it, and otherwise it
    /// waits. `true` when this call started it. A started turn can finish even
    /// if it goes over `quota`.
    #[allow(clippy::too_many_arguments)]
    pub fn send_to_thread(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        uid: Uuid,
        text: &str,
        vendor: Option<&str>,
        free: bool,
        quota: u64,
    ) -> Result<(SentMessage, bool)> {
        self.send_with_files(
            owner, thread, uid, text, vendor, free, quota, None, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_with_files(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        uid: Uuid,
        text: &str,
        vendor: Option<&str>,
        free: bool,
        quota: u64,
        files: Option<(&poimen_domain::access::ActorId, &[Uuid])>,
        handoff: Option<&str>,
        // The account the vendor chosen now runs with (#474). Used only when
        // this message chooses the vendor: first message or handoff.
        account: Option<&str>,
    ) -> Result<(SentMessage, bool)> {
        let ids = files.map_or(&[][..], |(_, ids)| ids);
        if let Some(old) = self.sent_with_files(thread, uid, text, ids)? {
            return Ok((old, false));
        }
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, thread, "Thread")?;
        if usage(&tx)? >= quota {
            return Err(ThreadError::QuotaExceeded);
        }
        // Its turn can start much later, and must not fail then.
        unused(&tx, owner, &row, uid)?;
        let key = thread.to_string();
        let exhausted = tx
            .query_row(
                "SELECT admitted>=max_turns FROM flow_chat_limits WHERE thread_uid=?1",
                [&key],
                |r| r.get::<_, bool>(0),
            )
            .optional()?;
        if exhausted == Some(true) {
            return Err(ThreadError::FlowTurnLimit);
        }
        if handoff.is_some() && exhausted.is_some() {
            return Err(ThreadError::Conflict);
        }
        if let Some(token) = handoff {
            let target = vendor.ok_or(ThreadError::VendorRequired)?;
            if !free || active_turn(&tx, thread)?.is_some() || queued(&tx, thread)? != 0 {
                return Err(ThreadError::Conflict);
            }
            // Changing the vendor, fencing off old sessions and starting the
            // reviewed prompt either all happen or all roll back together.
            let changed = tx.execute(
                "UPDATE thread_queues SET vendor=?2,paused=0
                 WHERE thread_uid=?1 AND vendor<>?2",
                params![key, target],
            )?;
            if changed != 1 {
                return Err(ThreadError::Conflict);
            }
            set_account(&tx, &key, target, account)?;
            tx.execute(
                "INSERT INTO thread_handoffs
                 SELECT uid,?2,?3,?4,seq+1,
                   (SELECT uid FROM thread_attempts WHERE thread_uid=?1 ORDER BY rowid DESC LIMIT 1)
                 FROM threads WHERE uid=?1",
                params![key, uid.to_string(), target, token],
            )?;
            tx.execute(
                "UPDATE thread_limits SET state='cancelled'
                 WHERE thread_uid=?1 AND state IN ('waiting','scheduled')",
                [&key],
            )?;
        }
        let queue: Option<(String, bool)> = tx
            .query_row(
                "SELECT vendor,paused FROM thread_queues WHERE thread_uid=?1",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let paused = match (&queue, vendor) {
            (Some((old, _)), Some(new)) if old != new => return Err(ThreadError::Conflict),
            (Some((_, paused)), _) => *paused,
            (None, None) => return Err(ThreadError::VendorRequired),
            (None, Some(new)) => {
                tx.execute(
                    "INSERT INTO thread_queues VALUES(?1,?2,0,0)",
                    params![key, new],
                )?;
                set_account(&tx, &key, new, account)?;
                false
            }
        };
        let outside_flow:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM flow_native_attempts n
            JOIN flow_tickets t ON t.attempt_uid=n.attempt_uid JOIN event_pattern_runs r USING(run_uid)
            WHERE n.thread_uid=?1 AND (n.closed OR r.state<>'running' OR EXISTS
            (SELECT 1 FROM flow_completions c WHERE c.attempt_uid=t.attempt_uid)))",[&key],|r|r.get(0))?;
        if outside_flow {
            return Err(ThreadError::Conflict);
        }
        if exhausted.is_some() {
            tx.execute(
                "UPDATE flow_chat_limits SET admitted=admitted+1 WHERE thread_uid=?1",
                [&key],
            )?;
        }
        let waiting = queued(&tx, thread)?;
        // The user stopped the older ones, not this one.
        let now = free && active_turn(&tx, thread)?.is_none() && (waiting == 0 || paused);
        if !now && waiting >= MAX_QUEUED {
            return Err(ThreadError::QueueFull);
        }
        tx.execute(
            "INSERT INTO thread_messages SELECT ?1,?2,coalesce(max(place),0)+1,?3,1,?4,'queued'
             FROM thread_messages WHERE thread_uid=?2",
            params![uid.to_string(), key, message_digest(text, ids), text],
        )?;
        // The reservation becomes durable in the same transaction as the message.
        if let Some((actor, ids)) = files {
            for (position, id) in ids.iter().enumerate() {
                let linked = tx.execute(
                    "INSERT OR IGNORE INTO thread_attachments
                     SELECT ?1, message_uid, ?2, uid FROM pending_attachments
                     WHERE uid=?3 AND actor=?4 AND message_uid=?5 AND confirmed=size AND expires_ms>?6",
                    params![key, position, id.to_string(), actor.as_str(), uid.to_string(), now_ms()],
                )?;
                if linked != 1 {
                    return Err(ThreadError::Invalid);
                }
            }
        }
        weigh(&tx, thread, text.len() as i64 + EVENT_COST)?;
        if now {
            start(&tx, owner, thread, uid)?;
        } else {
            queue_changed(&tx, thread)?;
            touch(&tx, owner, thread)?;
        }
        tx.commit()?;
        Ok((sent(&self.conn, thread, uid)?, now))
    }

    /// Start the first waiting message, if the queue can go on. It returns the
    /// text. The queue is paused when there is no space for another turn.
    pub fn next_message(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        quota: u64,
    ) -> Result<Option<String>> {
        let tx = self.thread_tx()?;
        let first: Option<String> = tx
            .query_row(
                "SELECT m.uid FROM thread_messages m JOIN thread_queues q USING(thread_uid)
                 WHERE thread_uid=?1 AND state='queued' AND paused=0 ORDER BY place LIMIT 1",
                [thread.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(first) = first else { return Ok(None) };
        if active_turn(&tx, thread)?.is_some() {
            return Ok(None);
        }
        let text = if usage(&tx)? >= quota {
            pause(&tx, thread)?;
            touch(&tx, owner, thread)?;
            None
        } else {
            let first = first.parse().map_err(|_| ThreadError::Invalid)?;
            Some(start(&tx, owner, thread, first)?)
        };
        tx.commit()?;
        Ok(text)
    }

    /// What waits cannot go on, because of `reason`.
    pub fn pause_queue(&mut self, owner: &MachineId, thread: Uuid, reason: &str) -> Result<()> {
        let tx = self.thread_tx()?;
        if pause(&tx, thread)? {
            let row = read_kind(&tx, thread, "Thread")?;
            observe(&tx, owner, &row, &row.status.phase, reason)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The waiting messages after place `after`, as many as fit one frame.
    pub fn thread_queue(&self, thread: Uuid, after: u64) -> Result<ThreadQueue> {
        read_kind(&self.conn, thread, "Thread")?;
        let key = thread.to_string();
        let (paused, version) = self
            .conn
            .query_row(
                "SELECT paused,version FROM thread_queues WHERE thread_uid=?1",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let mut queue = ThreadQueue {
            thread,
            version,
            paused,
            messages: vec![],
            next: None,
        };
        let mut query = self.conn.prepare_cached(
            "SELECT uid,place,version,text FROM thread_messages
             WHERE thread_uid=?1 AND state='queued' AND place>?2 ORDER BY place",
        )?;
        let mut rows = query.query(params![key, after as i64])?;
        let mut room = MAX_FRAME_LEN - ENVELOPE_BUDGET - 256;
        while let Some(row) = rows.next()? {
            let uid: String = row.get(0)?;
            let message = QueuedMessage {
                message: uid.parse().map_err(|_| ThreadError::Invalid)?,
                place: row.get(1)?,
                version: row.get(2)?,
                text: row.get(3)?,
            };
            let size = serde_json::to_vec(&message)?.len() + 1;
            if size > room {
                queue.next = queue.messages.last().map(|m: &QueuedMessage| m.place);
                break;
            }
            room -= size;
            queue.messages.push(message);
        }
        Ok(queue)
    }

    /// `version` is the one that the caller read. Repeating an edit is harmless.
    pub fn edit_message(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        uid: Uuid,
        version: u64,
        text: &str,
        quota: u64,
    ) -> Result<SentMessage> {
        let tx = self.thread_tx()?;
        read_kind(&tx, thread, "Thread")?;
        let old = message(&tx, thread, uid)?.ok_or(ThreadError::Missing)?;
        let Some(before) = old.text else {
            return Err(ThreadError::Conflict);
        };
        let done = before == text && old.version == version.saturating_add(1);
        if !done {
            if old.version != version {
                return Err(ThreadError::Conflict);
            }
            let more = text.len() as i64 - before.len() as i64;
            if more > 0 && usage(&tx)? >= quota {
                return Err(ThreadError::QuotaExceeded);
            }
            tx.execute(
                "UPDATE thread_messages SET text=?2,version=version+1 WHERE uid=?1",
                params![uid.to_string(), text],
            )?;
            weigh(&tx, thread, more)?;
            queue_changed(&tx, thread)?;
            touch(&tx, owner, thread)?;
        }
        let sent = sent(&tx, thread, uid)?;
        tx.commit()?;
        Ok(sent)
    }

    /// Take one message out of the queue. A started one is a conflict.
    pub fn remove_message(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        uid: Uuid,
    ) -> Result<SentMessage> {
        let tx = self.thread_tx()?;
        read_kind(&tx, thread, "Thread")?;
        let old = message(&tx, thread, uid)?.ok_or(ThreadError::Missing)?;
        match &*old.state {
            "removed" => {}
            "queued" => {
                unqueue(&tx, thread, uid, "removed")?;
                queue_changed(&tx, thread)?;
                touch(&tx, owner, thread)?;
            }
            _ => return Err(ThreadError::Conflict),
        }
        let sent = sent(&tx, thread, uid)?;
        tx.commit()?;
        Ok(sent)
    }

    /// Take every message out. `version` is the one of the queue that the
    /// caller read, so nobody clears what they did not see.
    pub fn clear_queue(&mut self, owner: &MachineId, thread: Uuid, version: u64) -> Result<()> {
        let seen = self.thread_queue(thread, u64::MAX >> 1)?.version;
        let tx = self.thread_tx()?;
        if queued(&tx, thread)? == 0 {
            return Ok(());
        }
        if seen != version {
            return Err(ThreadError::Conflict);
        }
        let all: Vec<String> = tx
            .prepare("SELECT uid FROM thread_messages WHERE thread_uid=?1 AND state='queued'")?
            .query_map([thread.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for uid in all {
            let uid = uid.parse().map_err(|_| ThreadError::Invalid)?;
            unqueue(&tx, thread, uid, "removed")?;
        }
        queue_changed(&tx, thread)?;
        touch(&tx, owner, thread)?;
        tx.commit()?;
        Ok(())
    }

    /// Let the waiting messages go on. An old request cannot undo a new pause.
    pub fn resume_queue(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        version: u64,
        quota: u64,
    ) -> Result<()> {
        let seen = self.thread_queue(thread, u64::MAX >> 1)?;
        if !seen.paused {
            return Ok(());
        }
        if seen.version != version {
            return Err(ThreadError::Conflict);
        }
        let tx = self.thread_tx()?;
        if usage(&tx)? >= quota {
            return Err(ThreadError::QuotaExceeded);
        }
        tx.execute(
            "UPDATE thread_queues SET paused=0,version=version+1 WHERE thread_uid=?1",
            [thread.to_string()],
        )?;
        touch(&tx, owner, thread)?;
        tx.commit()?;
        Ok(())
    }

    /// After a restart nothing that waits is sent without the user.
    pub fn pause_queues(&mut self, owner: &MachineId) -> Result<()> {
        let tx = self.thread_tx()?;
        let all: Vec<String> = tx
            .prepare("SELECT thread_uid FROM thread_queues WHERE paused=0")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for thread in all {
            let thread = thread.parse().map_err(|_| ThreadError::Invalid)?;
            if pause(&tx, thread)? {
                touch(&tx, owner, thread)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Ask for the end of `turn`. It ends here when the agent never got its
    /// message (`unsent`). Otherwise it stays pending until the agent answers
    /// or its process is gone. A finished turn does not change. `connection`
    /// has the order for the agent.
    pub fn cancel_turn(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        turn: Uuid,
        unsent: bool,
        connection: Option<&str>,
    ) -> Result<SentMessage> {
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, thread, "Thread")?;
        let old = message(&tx, thread, turn)?.ok_or(ThreadError::Missing)?;
        if old.state != "started" {
            return Err(ThreadError::Conflict);
        }
        let asked = read_kind(&tx, turn, "Turn")?;
        if asked.status.phase == WORKING {
            observe(&tx, owner, &asked, CANCEL_PENDING, "interrupted")?;
            observe(&tx, owner, &row, CANCEL_PENDING, "interrupted")?;
            if unsent {
                end_turn(&tx, owner, thread, turn, Ending::Cancelled)?;
            }
            if let Some(attempt) = live_attempt(&tx, thread)? {
                keep_connection(&tx, &attempt, connection)?;
            }
            // The agent can take its time, but nobody approves anything now.
            let asked: Vec<String> = tx
                .prepare(
                    "SELECT item FROM thread_requests
                     WHERE thread_uid=?1 AND turn_uid=?2 AND state='pending'",
                )?
                .query_map([thread.to_string(), turn.to_string()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for item in asked {
                close_item(&tx, thread, turn, item, Ending::Cancelled)?;
            }
        }
        tx.commit()?;
        sent(&self.conn, thread, turn)
    }

    /// What became of a correction, or `None` when the thread never got it.
    pub fn sent_correction(
        &self,
        thread: Uuid,
        turn: Uuid,
        uid: Uuid,
        text: &str,
    ) -> Result<Option<SentMessage>> {
        match message(&self.conn, thread, uid)? {
            None => Ok(None),
            Some(old) if old.digest == steer_digest(turn, text) => {
                sent(&self.conn, thread, uid).map(Some)
            }
            Some(_) => Err(ThreadError::Conflict),
        }
    }

    /// Save a correction before the agent gets it, as an open item of its turn.
    /// How the item closes says whether it was delivered.
    #[allow(clippy::too_many_arguments)]
    pub fn correct_turn(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        turn: Uuid,
        uid: Uuid,
        text: &str,
        quota: u64,
        connection: Option<&str>,
    ) -> Result<SentMessage> {
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, thread, "Thread")?;
        if row.status.phase != WORKING || active_turn(&tx, thread)? != Some(turn) {
            return Err(ThreadError::Conflict);
        }
        if usage(&tx)? >= quota {
            return Err(ThreadError::QuotaExceeded);
        }
        unused(&tx, owner, &row, uid)?;
        tx.execute(
            "INSERT INTO thread_messages SELECT ?1,?2,coalesce(max(place),0)+1,?3,1,NULL,'steered'
             FROM thread_messages WHERE thread_uid=?2",
            params![
                uid.to_string(),
                thread.to_string(),
                steer_digest(turn, text)
            ],
        )?;
        let item = format!("{STEER_ITEM}{uid}");
        open_item(&tx, thread, turn, item.clone(), ItemKind::UserMessage, None)?;
        write_text(&tx, thread, turn, &item, text)?;
        if let Some(attempt) = live_attempt(&tx, thread)? {
            keep_connection(&tx, &attempt, connection)?;
        }
        let sent = sent(&tx, thread, uid)?;
        tx.commit()?;
        Ok(sent)
    }

    /// Requests after place `after`, as many as fit one frame.
    pub fn thread_requests(
        &self,
        thread: Option<Uuid>,
        resolved: bool,
        after: u64,
    ) -> Result<ThreadRequests> {
        if let Some(thread) = thread {
            read_kind(&self.conn, thread, "Thread")?;
        }
        let mut query = self.conn.prepare_cached(&format!(
            "{REQUEST} WHERE (?1 IS NULL OR thread_uid=?1) AND (?2 OR state='pending')
             AND place>?3 ORDER BY place"
        ))?;
        let thread = thread.map(|t| t.to_string());
        let mut rows = query.query(params![thread, resolved, after as i64])?;
        let mut page = ThreadRequests {
            requests: vec![],
            next: None,
        };
        let mut room = MAX_FRAME_LEN - ENVELOPE_BUDGET - 64;
        while let Some(row) = rows.next()? {
            let row = request(row)?;
            let size = serde_json::to_vec(&row)?.len() + 1;
            if size > room {
                page.next = page.requests.last().map(|r| r.place);
                break;
            }
            room -= size;
            page.requests.push(row);
        }
        Ok(page)
    }

    /// Save the first answer to a request, before the agent gets it. `true`
    /// when this call decided. Repeating the call returns the same decision.
    /// Without an agent that waits (`connection`) nobody decides any more.
    /// Otherwise it is what a new daemon needs to send the answer.
    #[allow(clippy::too_many_arguments)]
    pub fn answer_request(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        uid: Uuid,
        request_id: Uuid,
        answer: &RequestAnswer,
        by: &str,
        connection: impl FnOnce(&ThreadRequest) -> Option<String>,
    ) -> Result<(ThreadRequest, bool)> {
        let tx = self.thread_tx()?;
        let old = read_request(&tx, thread, uid)?;
        let (option, ending) = choose(&old.ask, answer)?;
        if old.decision.is_none()
            && let (
                poimen_domain::thread::Ask::Permission { options, .. },
                RequestAnswer::Option { id },
            ) = (&old.ask, answer)
            && let Some(choice) = options
                .iter()
                .find(|choice| choice.id == *id && choice.kind.allows())
            && let Some(pin) = reviewed_ceiling(&tx, thread)?
            && (pin == PermissionMode::Deny
                || choice.kind == poimen_domain::thread::ChoiceKind::AllowAlways)
        {
            return Err(ThreadError::AboveFlowCeiling);
        }
        // It recognises a repeated answer. What the user wrote is not kept.
        let given = digest(&serde_json::to_string(answer)?);
        if let Some(first) = &old.decision {
            let same: bool = tx.query_row(
                "SELECT json_extract(decision,'$.digest') IS ?2
                 FROM thread_requests WHERE uid=?1",
                params![uid.to_string(), given],
                |r| r.get(0),
            )?;
            if first.request_id == request_id && same {
                return Ok((old, false));
            }
            return Err(ThreadError::Answered(first.clone()));
        }
        if old.state != "pending" {
            return Err(ThreadError::Conflict);
        }
        let decision = RequestDecision {
            request_id,
            accepted: ending == Ending::Done,
            option,
            by: by.into(),
            at_ms: now_ms() as i64,
        };
        let mut row = serde_json::to_value(&decision)?;
        row["digest"] = given.into();
        row["delivery"] = "sent".into();
        let of: Option<String> = tx.query_row(
            "SELECT json_extract(change,'$.of') FROM thread_events
             WHERE thread_uid=?1 AND turn_uid=?2 AND json_extract(change,'$.item')=?3
             ORDER BY seq LIMIT 1",
            params![thread.to_string(), old.turn.to_string(), old.item],
            |r| r.get(0),
        )?;
        row["of"] = of.into();
        tx.execute(
            "UPDATE thread_requests SET state='answered',decision=?2 WHERE uid=?1",
            params![uid.to_string(), row.to_string()],
        )?;
        close_item(&tx, thread, old.turn, old.item, ending)?;
        touch(&tx, owner, thread)?;
        let new = read_request(&tx, thread, uid)?;
        let attempt = live_attempt(&tx, thread)?.ok_or(ThreadError::Conflict)?;
        let state = connection(&new).ok_or(ThreadError::Conflict)?;
        keep_connection(&tx, &attempt, Some(&state))?;
        tx.commit()?;
        Ok((new, true))
    }

    /// Mark a notice read for every client. Reading it again changes nothing.
    pub fn read_attention(&mut self, owner: &MachineId, uid: Uuid) -> Result<Resource> {
        let tx = self.thread_tx()?;
        let row = read_kind(&tx, uid, ATTENTION)?;
        if row.status.phase != "read" {
            observe(&tx, owner, &row, "read", "read")?;
        }
        let row = read_kind(&tx, uid, ATTENTION)?;
        tx.commit()?;
        Ok(row)
    }

    pub fn active_turn(&self, thread: Uuid) -> Result<Option<Uuid>> {
        active_turn(&self.conn, thread)
    }

    /// The message of the turn in progress, unless it is being stopped.
    pub fn active_message(&self, thread: Uuid) -> Result<Option<String>> {
        let Some(turn) = active_turn(&self.conn, thread)? else {
            return Ok(None);
        };
        if read_kind(&self.conn, turn, "Turn")?.status.phase != WORKING {
            return Ok(None);
        }
        let mut text = String::new();
        let mut query = self.conn.prepare(
            "SELECT change FROM thread_events WHERE thread_uid=?1 AND turn_uid=?2 ORDER BY seq",
        )?;
        let mut rows = query.query([thread.to_string(), turn.to_string()])?;
        while let Some(row) = rows.next()? {
            match serde_json::from_str(&row.get::<_, String>(0)?)? {
                ThreadChange::ItemText { item, text: part } if item == "user" => text += &part,
                ThreadChange::ItemClosed { item, .. } if item == "user" => break,
                _ => {}
            }
        }
        Ok(Some(text))
    }

    /// No daemon goes on with the agent of the thread after this one.
    pub fn forget_connection(&mut self, thread: Uuid) -> Result<()> {
        let tx = self.thread_tx()?;
        if let Some(attempt) = live_attempt(&tx, thread)? {
            keep_connection(&tx, &attempt, None)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// One agent process serves a thread at a time.
    pub fn open_thread_attempt(
        &mut self,
        thread: Uuid,
        session: SessionId,
        connection: Option<&str>,
    ) -> Result<Uuid> {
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
        keep_connection(&tx, &uid.to_string(), connection)?;
        tx.commit()?;
        Ok(uid)
    }

    /// Save the state of the connection before the agent gets the lines in it.
    pub fn save_connection(&mut self, thread: Uuid, state: Option<&str>) -> Result<()> {
        let tx = self.thread_tx()?;
        // Without a process yet, it is saved when that one starts.
        if let Some(attempt) = live_attempt(&tx, thread)? {
            keep_connection(&tx, &attempt, state)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The agent process that a new daemon can go on with: its attempt, its
    /// last applied frame and the state of its connection.
    pub fn saved_connection(&self, thread: Uuid) -> Result<Option<(Uuid, u64, String)>> {
        let found: Option<(String, u64, String)> = self
            .conn
            .query_row(
                "SELECT uid,processed,state FROM thread_attempts
                 JOIN thread_connections ON attempt_uid=uid WHERE thread_uid=?1 AND ended=0",
                [thread.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        found
            .map(|(uid, seq, state)| {
                let uid = uid.parse().map_err(|_| ThreadError::Invalid)?;
                Ok((uid, seq, state))
            })
            .transpose()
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
                     SELECT 1 FROM resources WHERE kind='Turn'
                     AND phase IN ('working','cancel_pending') AND target=t.uid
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

    /// A ready agent did not receive any part of this turn. Its session and
    /// reader remain active, so only fail the turn and pause its queue.
    pub(crate) fn reject_prompt(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        why: Vec<AgentEvent>,
    ) -> Result<()> {
        let tx = self.thread_tx()?;
        apply(&tx, owner, thread, why)?;
        tx.commit()?;
        Ok(())
    }

    /// The agent process of the thread is gone, or never started. A turn that it
    /// left unfinished gets `why` and fails, or is cancelled if that was asked.
    pub fn interrupt_thread(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        why: Vec<AgentEvent>,
    ) -> Result<()> {
        let tx = self.thread_tx()?;
        if let Some(turn) = active_turn(&tx, thread)? {
            delivered(&tx, thread, turn, None, "lost")?;
            if read_kind(&tx, turn, "Turn")?.status.phase == CANCEL_PENDING {
                end_turn(&tx, owner, thread, turn, Ending::Cancelled)?;
            } else {
                apply(&tx, owner, thread, why)?;
            }
        }
        if let Some(turn) = active_turn(&tx, thread)? {
            end_turn(&tx, owner, thread, turn, Ending::Failed)?;
        }
        if let Some(attempt) = live_attempt(&tx, thread)? {
            keep_connection(&tx, &attempt, None)?;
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
    /// nothing still has to come, with no events. `connection` replaces the
    /// saved one.
    pub fn apply_agent_frame(
        &mut self,
        owner: &MachineId,
        attempt: Uuid,
        seq: u64,
        events: Vec<AgentEvent>,
        connection: Option<&str>,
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
        keep_connection(&tx, &attempt.to_string(), connection)?;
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

    /// A new thread `uid` that starts from `source` up to `turn` (all of it
    /// without one). `source` is not changed. Repeating the call returns it.
    pub fn fork_thread(
        &mut self,
        owner: &MachineId,
        source: Uuid,
        uid: Uuid,
        turn: Option<Uuid>,
        title: &str,
        cwd: &Path,
    ) -> Result<ThreadRecord> {
        let from = self.thread(source)?;
        if let Some(origin) = self.thread_origin(uid)? {
            return match origin.thread == source && origin.turn == turn {
                true => self.thread(uid),
                false => Err(ThreadError::Conflict),
            };
        }
        let turns = self.ended_turns(source)?;
        // Only a turn of this thread that is over.
        if turn.is_some_and(|t| !turns.contains(&t)) {
            return Err(ThreadError::Invalid);
        }
        // A native copy has all of the session: only when the fork starts at its end.
        let native = (turn.is_none() || turn == turns.last().copied())
            && self.active_turn(source)?.is_none();
        let session = match native {
            true => self.last_provider_session(source)?,
            false => None,
        };
        let workspace = from
            .resource
            .workspace
            .parse()
            .map_err(|_| ThreadError::Invalid)?;
        let record = self.create_thread(
            owner,
            workspace,
            uid,
            title,
            cwd,
            from.role.as_deref(),
            from.mode,
        )?;
        let tx = self.thread_tx()?;
        tx.execute(
            "INSERT INTO thread_forks VALUES(?1,?2,?3,?4)",
            params![
                uid.to_string(),
                source.to_string(),
                turn.map(|t| t.to_string()),
                session
            ],
        )?;
        // A fork can outlive its source. Only retain the history it inherits.
        tx.execute(
            "INSERT INTO thread_attachments
             SELECT ?1,a.message_uid,a.position,a.uid FROM thread_attachments a
             LEFT JOIN thread_messages m ON m.uid=a.message_uid AND m.thread_uid=?2
             WHERE a.thread_uid=?2 AND (m.uid IS NULL OR (m.state='started'
               AND m.uid IN (SELECT turn_uid FROM thread_events WHERE thread_uid=?2
                 AND json_extract(change,'$.op')='turn_ended'
                 AND (?3 IS NULL OR seq <= (SELECT max(seq) FROM thread_events
                   WHERE thread_uid=?2 AND turn_uid=?3)))))",
            params![
                uid.to_string(),
                source.to_string(),
                turn.map(|t| t.to_string())
            ],
        )?;
        if let Some(vendor) = &from.vendor {
            tx.execute(
                "INSERT INTO thread_queues VALUES(?1,?2,0,0)",
                params![uid.to_string(), vendor],
            )?;
        }
        // A fork keeps the account of its source (#474).
        tx.execute(
            "INSERT INTO thread_accounts SELECT ?1,provider,account
             FROM thread_accounts WHERE thread_uid=?2",
            params![uid.to_string(), source.to_string()],
        )?;
        tx.commit()?;
        drop(record);
        self.thread(uid)
    }

    pub fn thread_origin(&self, thread: Uuid) -> Result<Option<ThreadOrigin>> {
        let row: Option<(String, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT source_thread,source_turn,provider_session FROM thread_forks
                 WHERE thread_uid=?1",
                [thread.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let uid = |t: String| t.parse().map_err(|_| ThreadError::Invalid);
        row.map(|(source, turn, provider_session)| {
            Ok(ThreadOrigin {
                thread: uid(source)?,
                turn: turn.map(uid).transpose()?,
                provider_session,
            })
        })
        .transpose()
    }

    pub(crate) fn sent_handoff(
        &self,
        thread: Uuid,
        request: Uuid,
        vendor: &str,
        token: &str,
        text: &str,
    ) -> Result<Option<SentMessage>> {
        let Some(old) = self.sent_message(thread, request, text)? else {
            return Ok(None);
        };
        let same: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_handoffs
             WHERE thread_uid=?1 AND turn_uid=?2 AND vendor=?3 AND confirmation=?4)",
            params![thread.to_string(), request.to_string(), vendor, token],
            |r| r.get(0),
        )?;
        if !same {
            return Err(ThreadError::Conflict);
        }
        Ok(Some(old))
    }

    pub(crate) fn handoff_context(&self, thread: Uuid) -> Result<String> {
        let until = self.ended_turns(thread)?.last().copied();
        let summary = if until.is_some() {
            self.summary(thread, until)?
        } else {
            self.continuation(thread)?.summary
        };
        Ok(summary.unwrap_or_default())
    }

    /// The provider session of the last agent process that named one.
    fn last_provider_session(&self, thread: Uuid) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT provider_session FROM thread_attempts
                 WHERE thread_uid=?1 AND provider_session IS NOT NULL
                 AND rowid > coalesce((SELECT rowid FROM thread_attempts WHERE uid=(
                   SELECT previous_attempt FROM thread_handoffs WHERE thread_uid=?1
                   ORDER BY first_seq DESC LIMIT 1)),0)
                 ORDER BY rowid DESC LIMIT 1",
                [thread.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Turns that ended, oldest first.
    fn ended_turns(&self, thread: Uuid) -> Result<Vec<Uuid>> {
        let mut query = self.conn.prepare_cached(
            "SELECT turn_uid FROM thread_events WHERE thread_uid=?1
             AND json_extract(change,'$.op')='turn_ended' ORDER BY seq",
        )?;
        let rows = query.query_map([thread.to_string()], |r| r.get::<_, String>(0))?;
        rows.map(|t| t?.parse().map_err(|_| ThreadError::Invalid))
            .collect()
    }

    /// How the next agent process of `thread` begins: with its own provider
    /// session, with the copy of a fork, and the summary it reads otherwise.
    pub fn continuation(&self, thread: Uuid) -> Result<Continuation> {
        if let Some(session) = self.last_provider_session(thread)? {
            let until = self.ended_turns(thread)?.last().copied();
            return Ok(Continuation {
                resume: Some(session),
                summary: self.summary(thread, until)?,
                ..Continuation::default()
            });
        }
        // The first turn after a handoff starts from its edited text alone,
        // even on a fork with an inherited native session.
        if self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_handoffs WHERE thread_uid=?1)",
            [thread.to_string()],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(Continuation::default());
        }
        let Some(origin) = self.thread_origin(thread)? else {
            return Ok(Continuation::default());
        };
        let until = match origin.turn {
            Some(turn) => Some(turn),
            None => self.ended_turns(origin.thread)?.last().copied(),
        };
        Ok(Continuation {
            fork: origin.provider_session,
            summary: self.summary(origin.thread, until)?,
            ..Continuation::default()
        })
    }

    /// What the user and the agent said, up to the end of `until`.
    fn summary(&self, thread: Uuid, until: Option<Uuid>) -> Result<Option<String>> {
        let Some(until) = until else { return Ok(None) };
        let mut query = self.conn.prepare_cached(
            "SELECT turn_uid,change FROM thread_events WHERE thread_uid=?1
             AND seq>=coalesce((SELECT max(first_seq) FROM thread_handoffs WHERE thread_uid=?1),0)
             AND seq<=(SELECT max(seq) FROM thread_events WHERE thread_uid=?1 AND turn_uid=?2)
             ORDER BY seq",
        )?;
        let mut rows = query.query([thread.to_string(), until.to_string()])?;
        let (mut said, mut kinds) = (String::new(), std::collections::BTreeMap::new());
        while let Some(row) = rows.next()? {
            match serde_json::from_str(&row.get::<_, String>(1)?)? {
                ThreadChange::ItemOpened { item, kind, .. } => {
                    let who = match kind {
                        ItemKind::UserMessage => "User",
                        ItemKind::AgentMessage => "Agent",
                        _ => continue,
                    };
                    said.push_str(&format!("\n{who}: "));
                    kinds.insert(item, ());
                }
                ThreadChange::ItemText { item, text } if kinds.contains_key(&item) => {
                    said.push_str(&text)
                }
                _ => {}
            }
        }
        if said.is_empty() {
            return Ok(None);
        }
        let start = said.ceil_char_boundary(said.len().saturating_sub(MAX_SUMMARY));
        Ok(Some(format!(
            "[Poimen] This conversation goes on from an earlier one that you cannot see. \
             Here is what was said, the most recent part if it was long:\n{}\n[End of the earlier conversation]",
            said[start..].trim()
        )))
    }

    /// Publish the recovery handle before touching any worktree file.
    pub(crate) fn save_backup(
        &mut self,
        thread: Uuid,
        id: Uuid,
        commit: &str,
        paths: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO thread_backups VALUES(?1,?2,?3,?4)",
            params![
                id.to_string(),
                thread.to_string(),
                commit,
                serde_json::to_string(paths)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn backups(&self, thread: Uuid) -> Result<Vec<Uuid>> {
        let mut query = self.conn.prepare_cached(
            "SELECT id FROM thread_backups WHERE thread_uid=?1 ORDER BY rowid DESC",
        )?;
        let ids = query.query_map([thread.to_string()], |r| r.get::<_, String>(0))?;
        ids.map(|id| id?.parse().map_err(|_| ThreadError::Invalid))
            .collect()
    }

    pub(crate) fn backup(
        &self,
        thread: Uuid,
        id: Uuid,
    ) -> Result<(String, std::collections::BTreeMap<String, String>)> {
        let row: (String, String) = self
            .conn
            .query_row(
                "SELECT commit_id,paths FROM thread_backups WHERE thread_uid=?1 AND id=?2",
                params![thread.to_string(), id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(ThreadError::Missing)?;
        Ok((row.0, serde_json::from_str(&row.1)?))
    }

    /// What happened to the checkpoint of one edge of a turn (P64).
    pub fn record_checkpoint(
        &mut self,
        thread: Uuid,
        turn: Uuid,
        point: &TurnCheckpoint,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO thread_checkpoints VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(thread_uid,turn_uid,edge) DO UPDATE SET state=excluded.state,
             refname=excluded.refname, commit_id=excluded.commit_id, detail=excluded.detail,
             at_ms=excluded.at_ms",
            params![
                thread.to_string(),
                turn.to_string(),
                point.edge,
                point.state,
                point.refname,
                point.commit,
                point.detail,
                point.at_ms
            ],
        )?;
        Ok(())
    }

    /// Oldest turn first.
    pub fn thread_checkpoints(&self, thread: Uuid) -> Result<Vec<TurnCheckpoint>> {
        self.thread(thread)?;
        let mut query = self.conn.prepare_cached(
            "SELECT turn_uid,edge,state,refname,commit_id,detail,at_ms FROM thread_checkpoints
             WHERE thread_uid=?1 ORDER BY at_ms, rowid",
        )?;
        let rows = query.query_map([thread.to_string()], |r| {
            Ok(TurnCheckpoint {
                turn: r.get::<_, String>(0)?.parse().unwrap_or_default(),
                edge: r.get(1)?,
                state: r.get(2)?,
                refname: r.get(3)?,
                commit: r.get(4)?,
                detail: r.get(5)?,
                at_ms: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget checkpoints whose references were deleted.
    pub fn forget_checkpoints(&mut self, thread: Uuid, refs: &[String]) -> Result<()> {
        for name in refs {
            self.conn.execute(
                "DELETE FROM thread_checkpoints WHERE thread_uid=?1 AND refname=?2",
                params![thread.to_string(), name],
            )?;
        }
        Ok(())
    }

    /// A note from Poimen in the turn that is going on (an item of kind `notice`).
    pub fn notice(
        &mut self,
        owner: &MachineId,
        thread: Uuid,
        item: &str,
        text: &str,
    ) -> Result<()> {
        let tx = self.thread_tx()?;
        let Some(turn) = active_turn(&tx, thread)? else {
            return Ok(());
        };
        open_item(&tx, thread, turn, item.into(), ItemKind::Notice, None)?;
        write_text(&tx, thread, turn, item, text)?;
        close_item(&tx, thread, turn, item.into(), Ending::Done)?;
        touch(&tx, owner, thread)?;
        tx.commit()?;
        Ok(())
    }

    /// The last usage limit of a thread (P69).
    pub fn thread_limit(&self, thread: Uuid) -> Result<Option<ThreadLimit>> {
        Ok(self
            .conn
            .query_row(
                "SELECT turn_uid,resets_at_ms,seen_at_ms,state,message FROM thread_limits
                 WHERE thread_uid=?1",
                [thread.to_string()],
                |r| {
                    Ok(ThreadLimit {
                        turn: r.get::<_, String>(0)?.parse().unwrap_or_default(),
                        resets_at_ms: r.get(1)?,
                        seen_at_ms: r.get(2)?,
                        state: r.get(3)?,
                        message: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// The operator allows one continuation with `message` once the limit ends.
    /// Only a limit with a time that has not come yet, and that waits.
    pub fn schedule_after_limit(
        &mut self,
        thread: Uuid,
        message: &str,
        now_ms: i64,
    ) -> Result<ThreadLimit> {
        let limit = self.thread_limit(thread)?.ok_or(ThreadError::Missing)?;
        match (&*limit.state, limit.resets_at_ms) {
            ("scheduled", _) if limit.message.as_deref() == Some(message) => return Ok(limit),
            ("waiting", Some(at)) if at > now_ms => {}
            ("waiting", _) => return Err(ThreadError::Invalid),
            _ => return Err(ThreadError::Conflict),
        }
        self.conn.execute(
            "UPDATE thread_limits SET state='scheduled', message=?2 WHERE thread_uid=?1 AND state='waiting'",
            params![thread.to_string(), message],
        )?;
        self.thread_limit(thread)?.ok_or(ThreadError::Missing)
    }

    /// Scheduled continuations whose limit has ended.
    pub fn due_continuations(&self, now_ms: i64) -> Result<Vec<(Uuid, ThreadLimit)>> {
        let mut query = self.conn.prepare_cached(
            "SELECT thread_uid FROM thread_limits WHERE state='scheduled' AND resets_at_ms<=?1",
        )?;
        let threads: Vec<String> = query
            .query_map([now_ms], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = vec![];
        for thread in threads {
            let uid: Uuid = thread.parse().map_err(|_| ThreadError::Invalid)?;
            if let Some(limit) = self.thread_limit(uid)? {
                out.push((uid, limit));
            }
        }
        Ok(out)
    }

    /// The earliest time a scheduled continuation is due.
    pub fn next_continuation_ms(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT min(resets_at_ms) FROM thread_limits WHERE state='scheduled'",
            [],
            |r| r.get(0),
        )?)
    }

    /// Mark it sent. `false` if it was not scheduled any more.
    pub fn continued_after_limit(&mut self, thread: Uuid, turn: Uuid) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE thread_limits SET state='done'
             WHERE thread_uid=?1 AND turn_uid=?2 AND state='scheduled'",
            params![thread.to_string(), turn.to_string()],
        )? == 1)
    }

    /// The user did something else with the thread: nothing goes on by itself.
    pub fn cancel_continuation(&mut self, thread: Uuid) -> Result<()> {
        self.conn.execute(
            "UPDATE thread_limits SET state='cancelled'
             WHERE thread_uid=?1 AND state IN ('waiting','scheduled')",
            [thread.to_string()],
        )?;
        Ok(())
    }

    /// Usage of every turn of a thread (P68).
    pub fn thread_usage(&self, thread: Uuid) -> Result<ThreadUsage> {
        self.thread(thread)?;
        // A resumed provider session can span several attempts. Use its ID when
        // known, keeping unnamed attempts in a separate namespace. Resolve this
        // at read time so the same rule applies to previously stored turns.
        let mut query = self.conn.prepare_cached(
            "SELECT u.turn_uid,
                    COALESCE('session:' || a.provider_session, 'attempt:' || u.attempt_uid),
                    u.vendor, u.usage
             FROM thread_usage u LEFT JOIN thread_attempts a
               ON a.uid=u.attempt_uid AND a.thread_uid=u.thread_uid
             WHERE u.thread_uid=?1 ORDER BY u.rowid",
        )?;
        let mut rows = Vec::new();
        let mut turns = Vec::new();
        for row in query.query_map([thread.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, String>(3)?,
            ))
        })? {
            let (turn, cost_key, vendor, usage): (String, Option<String>, Option<String>, String) =
                row?;
            let usage: Usage = serde_json::from_str(&usage)?;
            turns.push(TurnUsage {
                turn: turn.parse().map_err(|_| ThreadError::Invalid)?,
                vendor: vendor.clone(),
                usage: usage.clone(),
            });
            rows.push((cost_key, vendor, usage));
        }
        let omitted = turns.len().saturating_sub(USAGE_TURNS);
        turns.drain(..omitted);
        Ok(ThreadUsage {
            thread,
            turns,
            omitted: omitted as u64,
            totals: usage_totals(&rows),
        })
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
        clear_thread(&tx, owner, uid)?;
        purge(&tx, owner, &row)?;
        tx.execute("DELETE FROM threads WHERE uid=?1", [&key])?;
        tx.commit()?;
        Ok(())
    }
}

fn reviewed_ceiling(db: &Connection, thread: Uuid) -> Result<Option<PermissionMode>> {
    Ok(db
        .query_row(
            "SELECT coalesce(g.ceiling,'deny') FROM flow_chat_limits f
        LEFT JOIN flow_chat_grants g USING(thread_uid) WHERE f.thread_uid=?1",
            [thread.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|mode| PermissionMode::parse(&mode).unwrap_or(PermissionMode::Deny)))
}

/// Record the account of the vendor that a message chose, or that it has none.
fn set_account(
    tx: &rusqlite::Transaction<'_>,
    thread: &str,
    vendor: &str,
    account: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM thread_accounts WHERE thread_uid=?1", [thread])?;
    if let Some(id) = account {
        tx.execute(
            "INSERT INTO thread_accounts VALUES(?1,?2,?3)",
            params![thread, vendor, id],
        )?;
    }
    Ok(())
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

impl Store {
    /// Project a verified receipt once. Both the marker and the notice commit
    /// together, independently of the network acknowledgement. Never put
    /// untrusted terminal bytes or a remote supplied filename in a notice.
    pub(crate) fn context_notice(
        &mut self,
        owner: &MachineId,
        s: &poimen_protocol::v2::context::Scope,
        base: Option<&poimen_protocol::v2::context::Manifest>,
        quota: u64,
    ) -> Result<bool> {
        let c = self.context(s.attempt).map_err(|_| ThreadError::Missing)?;
        if c.scope != *s || c.state == "revoked" || c.result.is_some() {
            return Ok(false);
        }
        let claim = self
            .assignment_claim_record(s.assignment)
            .map_err(|_| ThreadError::Missing)?
            .ok_or(ThreadError::Missing)?;
        let Some(fence) = claim.fence else {
            return Ok(false);
        };
        let Some(receipt) = self
            .result_receipt(s.attempt, fence)
            .map_err(|_| ThreadError::Missing)?
        else {
            return Ok(false);
        };
        let record = self.thread(s.thread)?;
        if record.resource.workspace != s.workspace
            || record.resource.owner_machine != owner.as_str()
            || receipt.destination != s.machine
            || receipt.origin != s.origin
            || receipt.assignment_uid != s.assignment
            || claim.attempt_uid != Some(s.attempt)
            || claim.destination != s.machine
        {
            return Err(ThreadError::Invalid);
        }
        let original = &c.manifest;
        let changed = record.seq != s.revision
            || base.is_none_or(|b| b.commit != original.commit || b.worktree != original.worktree);
        let disposition = if changed {
            "review required"
        } else {
            "base unchanged"
        };
        let text = format!(
            "Remote result {} ({disposition})\nTask {} / attempt {} / fence {fence}\nMachine {} / profile {}\nSource turn {} / revision {} / current {}\nInput SHA-256 {}\nCommit {} / current {}\nWorktree {} / current {}\nVerified output {} SHA-256 {}. Reference only. Content withheld. No patch applied.",
            receipt.result_uid,
            s.assignment,
            s.attempt,
            s.machine,
            s.provider,
            s.turn,
            s.revision,
            record.seq,
            s.manifest_sha256,
            original.commit.as_deref().unwrap_or("none"),
            base.and_then(|b| b.commit.as_deref()).unwrap_or("none"),
            original.worktree.as_deref().unwrap_or("none"),
            base.and_then(|b| b.worktree.as_deref()).unwrap_or("none"),
            receipt.result_uid,
            receipt.digest
        );
        let tx = self.thread_tx()?;
        if usage(&tx)?.saturating_add(text.len() as u64 + 1024) > quota {
            return Err(ThreadError::QuotaExceeded);
        }
        if tx.execute("UPDATE context_grants SET result=?2 WHERE attempt=?1 AND result IS NULL AND state!='revoked'",
            params![s.attempt.to_string(),text])?!=1 {return Ok(false);}
        let item = format!("remote-result:{}", receipt.result_uid);
        // Keep the current turn cursor stable if another turn started. The
        // source turn and its revision are explicitly identified in the note.
        let last: String = tx.query_row(
            "SELECT turn_uid FROM thread_events WHERE thread_uid=?1 ORDER BY seq DESC LIMIT 1",
            [s.thread.to_string()],
            |r| r.get(0),
        )?;
        let turn = last.parse().map_err(|_| ThreadError::Invalid)?;
        open_item(&tx, s.thread, turn, item.clone(), ItemKind::Notice, None)?;
        write_text(&tx, s.thread, turn, &item, &text)?;
        close_item(&tx, s.thread, turn, item, Ending::Done)?;
        touch(&tx, owner, s.thread)?;
        tx.commit()?;
        Ok(true)
    }
}
