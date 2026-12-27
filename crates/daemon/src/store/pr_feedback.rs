//! Durable PR CI & review-comment feedback tracking per conversation thread (P72 / #345).
//!
//! Guarantees:
//! - Draft-only by default (`auto_send = 0`); auto-send requires explicit per-thread operator
//!   authorization and has a strict repetition cap (`max_auto_sends`).
//! - Primary key `(thread_uid, dedup_key)` guarantees every CI failure or review comment is
//!   recorded and delivered at most once.
//! - Stores PR state (`open`/`closed`/`merged`), rate-limit reset timestamps, `etag`, and
//!   `last_polled_at_ms` so polling stops on close, respects API limits, and reports data age.

use super::{Store, db_err, now_ms};
use rusqlite::{OptionalExtension, params};
use std::io;
use uuid::Uuid;

pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
pub const MIN_POLL_INTERVAL_SECS: u64 = 30;
pub const MAX_POLL_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_MAX_AUTO_SENDS: u32 = 3;
pub const MAX_AUTO_SENDS_CAP: u32 = 20;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pr_feedback_watches (
        thread_uid             TEXT PRIMARY KEY REFERENCES threads(uid) ON DELETE CASCADE,
        pr_url                 TEXT NOT NULL,
        pr_state               TEXT NOT NULL CHECK(pr_state IN ('open','closed','merged')),
        auto_send              INTEGER NOT NULL CHECK(auto_send IN (0,1)),
        max_auto_sends         INTEGER NOT NULL CHECK(max_auto_sends BETWEEN 0 AND 20),
        auto_sends_used        INTEGER NOT NULL CHECK(auto_sends_used >= 0),
        poll_interval_secs     INTEGER NOT NULL CHECK(poll_interval_secs BETWEEN 30 AND 3600),
        last_polled_at_ms      INTEGER,
        rate_limit_remaining   INTEGER,
        rate_limit_reset_at_ms INTEGER,
        etag                   TEXT,
        updated_at_ms          INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS pr_feedback_items (
        thread_uid            TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        dedup_key             TEXT NOT NULL,
        kind                  TEXT NOT NULL CHECK(kind IN ('ci_failure','review_comment','issue_comment')),
        source_author         TEXT NOT NULL,
        title                 TEXT NOT NULL,
        body                  TEXT NOT NULL,
        observed_at_ms        INTEGER NOT NULL,
        status                TEXT NOT NULL CHECK(status IN ('draft','sent','dismissed')),
        draft_message         TEXT NOT NULL,
        delivered_message_uid TEXT,
        PRIMARY KEY (thread_uid, dedup_key)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS idx_pr_feedback_items_thread_obs
        ON pr_feedback_items(thread_uid, observed_at_ms);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

impl PrState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            "merged" => Some(Self::Merged),
            _ => None,
        }
    }

    pub fn is_closed(self) -> bool {
        !matches!(self, Self::Open)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackKind {
    CiFailure,
    ReviewComment,
    IssueComment,
}

impl FeedbackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CiFailure => "ci_failure",
            Self::ReviewComment => "review_comment",
            Self::IssueComment => "issue_comment",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ci_failure" => Some(Self::CiFailure),
            "review_comment" => Some(Self::ReviewComment),
            "issue_comment" => Some(Self::IssueComment),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackStatus {
    Draft,
    Sent,
    Dismissed,
}

impl FeedbackStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Sent => "sent",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "draft" => Some(Self::Draft),
            "sent" => Some(Self::Sent),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFeedbackWatch {
    pub thread_uid: Uuid,
    pub pr_url: String,
    pub pr_state: PrState,
    pub auto_send: bool,
    pub max_auto_sends: u32,
    pub auto_sends_used: u32,
    pub poll_interval_secs: u64,
    pub last_polled_at_ms: Option<u64>,
    pub rate_limit_remaining: Option<u32>,
    pub rate_limit_reset_at_ms: Option<u64>,
    pub etag: Option<String>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFeedbackItem {
    pub thread_uid: Uuid,
    pub dedup_key: String,
    pub kind: FeedbackKind,
    pub source_author: String,
    pub title: String,
    pub body: String,
    pub observed_at_ms: u64,
    pub status: FeedbackStatus,
    pub draft_message: String,
    pub delivered_message_uid: Option<String>,
}

fn row_to_watch(r: &rusqlite::Row<'_>) -> rusqlite::Result<PrFeedbackWatch> {
    let uid_raw: String = r.get(0)?;
    let thread_uid = Uuid::parse_str(&uid_raw).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(io::Error::other("invalid thread_uid")),
        )
    })?;
    let state_raw: String = r.get(2)?;
    let pr_state = PrState::parse(&state_raw).unwrap_or(PrState::Open);
    let auto_send_i: i64 = r.get(3)?;
    let max_auto: i64 = r.get(4)?;
    let used_auto: i64 = r.get(5)?;
    let poll_secs: i64 = r.get(6)?;
    let last_polled: Option<i64> = r.get(7)?;
    let rl_rem: Option<i64> = r.get(8)?;
    let rl_reset: Option<i64> = r.get(9)?;
    let etag: Option<String> = r.get(10)?;
    let updated: i64 = r.get(11)?;
    Ok(PrFeedbackWatch {
        thread_uid,
        pr_url: r.get(1)?,
        pr_state,
        auto_send: auto_send_i != 0,
        max_auto_sends: max_auto.max(0) as u32,
        auto_sends_used: used_auto.max(0) as u32,
        poll_interval_secs: poll_secs.max(1) as u64,
        last_polled_at_ms: last_polled.map(|v| v.max(0) as u64),
        rate_limit_remaining: rl_rem.map(|v| v.max(0) as u32),
        rate_limit_reset_at_ms: rl_reset.map(|v| v.max(0) as u64),
        etag,
        updated_at_ms: updated.max(0) as u64,
    })
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<PrFeedbackItem> {
    let uid_raw: String = r.get(0)?;
    let thread_uid = Uuid::parse_str(&uid_raw).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(io::Error::other("invalid thread_uid")),
        )
    })?;
    let kind_raw: String = r.get(2)?;
    let status_raw: String = r.get(7)?;
    let observed: i64 = r.get(6)?;
    Ok(PrFeedbackItem {
        thread_uid,
        dedup_key: r.get(1)?,
        kind: FeedbackKind::parse(&kind_raw).unwrap_or(FeedbackKind::ReviewComment),
        source_author: r.get(3)?,
        title: r.get(4)?,
        body: r.get(5)?,
        observed_at_ms: observed.max(0) as u64,
        status: FeedbackStatus::parse(&status_raw).unwrap_or(FeedbackStatus::Draft),
        draft_message: r.get(8)?,
        delivered_message_uid: r.get(9)?,
    })
}

impl Store {
    /// Register or update the PR linked to `thread_uid` for CI/review feedback tracking.
    /// Defaults to draft-only (`auto_send = false`, `max_auto_sends = 3`).
    pub fn watch_pr_feedback(
        &self,
        thread_uid: Uuid,
        pr_url: &str,
        poll_interval_secs: u64,
    ) -> io::Result<PrFeedbackWatch> {
        if !(MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS).contains(&poll_interval_secs) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "poll_interval_secs must be within {MIN_POLL_INTERVAL_SECS}..={MAX_POLL_INTERVAL_SECS}"
                ),
            ));
        }
        let key = thread_uid.to_string();
        let now = now_ms() as i64;
        self.conn
            .execute(
                "INSERT INTO pr_feedback_watches \
                 (thread_uid, pr_url, pr_state, auto_send, max_auto_sends, auto_sends_used, \
                  poll_interval_secs, last_polled_at_ms, rate_limit_remaining, \
                  rate_limit_reset_at_ms, etag, updated_at_ms) \
                 VALUES (?1, ?2, 'open', 0, ?3, 0, ?4, NULL, NULL, NULL, NULL, ?5) \
                 ON CONFLICT(thread_uid) DO UPDATE SET \
                   pr_url = excluded.pr_url, \
                   poll_interval_secs = excluded.poll_interval_secs, \
                   updated_at_ms = excluded.updated_at_ms",
                params![
                    key,
                    pr_url,
                    i64::from(DEFAULT_MAX_AUTO_SENDS),
                    poll_interval_secs as i64,
                    now
                ],
            )
            .map_err(db_err)?;
        self.pr_feedback_watch(thread_uid)?
            .ok_or_else(|| io::Error::other("watch missing after upsert"))
    }

    pub fn pr_feedback_watch(&self, thread_uid: Uuid) -> io::Result<Option<PrFeedbackWatch>> {
        self.conn
            .query_row(
                "SELECT thread_uid, pr_url, pr_state, auto_send, max_auto_sends, auto_sends_used, \
                 poll_interval_secs, last_polled_at_ms, rate_limit_remaining, \
                 rate_limit_reset_at_ms, etag, updated_at_ms \
                 FROM pr_feedback_watches WHERE thread_uid = ?1",
                [thread_uid.to_string()],
                row_to_watch,
            )
            .optional()
            .map_err(db_err)
    }

    /// Explicitly authorize or disable auto-send for a single thread with a strict maximum count.
    pub fn set_pr_feedback_auto_send(
        &self,
        thread_uid: Uuid,
        enabled: bool,
        max_auto_sends: u32,
    ) -> io::Result<PrFeedbackWatch> {
        if max_auto_sends > MAX_AUTO_SENDS_CAP {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("max_auto_sends must be <= {MAX_AUTO_SENDS_CAP}"),
            ));
        }
        let changed = self
            .conn
            .execute(
                "UPDATE pr_feedback_watches \
                 SET auto_send = ?2, max_auto_sends = ?3, updated_at_ms = ?4 \
                 WHERE thread_uid = ?1",
                params![
                    thread_uid.to_string(),
                    i64::from(enabled),
                    i64::from(max_auto_sends),
                    now_ms() as i64
                ],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no PR feedback watch for thread {thread_uid}"),
            ));
        }
        self.pr_feedback_watch(thread_uid)?
            .ok_or_else(|| io::Error::other("watch missing after update"))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_pr_poll_metadata(
        &self,
        thread_uid: Uuid,
        pr_state: PrState,
        polled_at_ms: u64,
        rate_limit_remaining: Option<u32>,
        rate_limit_reset_at_ms: Option<u64>,
        etag: Option<&str>,
    ) -> io::Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE pr_feedback_watches \
                 SET pr_state = ?2, last_polled_at_ms = ?3, rate_limit_remaining = ?4, \
                     rate_limit_reset_at_ms = ?5, etag = COALESCE(?6, etag), updated_at_ms = ?3 \
                 WHERE thread_uid = ?1",
                params![
                    thread_uid.to_string(),
                    pr_state.as_str(),
                    polled_at_ms as i64,
                    rate_limit_remaining.map(i64::from),
                    rate_limit_reset_at_ms.map(|v| v as i64),
                    etag
                ],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no PR feedback watch for thread {thread_uid}"),
            ));
        }
        Ok(())
    }

    /// Insert one external feedback item if its `(thread_uid, dedup_key)` has never been seen.
    /// Returns `true` if newly inserted, `false` if duplicate.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_pr_feedback_item_once(
        &self,
        thread_uid: Uuid,
        dedup_key: &str,
        kind: FeedbackKind,
        source_author: &str,
        title: &str,
        body: &str,
        observed_at_ms: u64,
        draft_message: &str,
    ) -> io::Result<bool> {
        let inserted = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO pr_feedback_items \
                 (thread_uid, dedup_key, kind, source_author, title, body, observed_at_ms, \
                  status, draft_message, delivered_message_uid) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'draft', ?8, NULL)",
                params![
                    thread_uid.to_string(),
                    dedup_key,
                    kind.as_str(),
                    source_author,
                    title,
                    body,
                    observed_at_ms as i64,
                    draft_message
                ],
            )
            .map_err(db_err)?;
        Ok(inserted > 0)
    }

    pub fn mark_pr_feedback_sent(
        &self,
        thread_uid: Uuid,
        dedup_key: &str,
        message_uid: Uuid,
        count_as_auto_send: bool,
    ) -> io::Result<bool> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let changed = tx
            .execute(
                "UPDATE pr_feedback_items \
                 SET status = 'sent', delivered_message_uid = ?3 \
                 WHERE thread_uid = ?1 AND dedup_key = ?2 AND status = 'draft'",
                params![thread_uid.to_string(), dedup_key, message_uid.to_string()],
            )
            .map_err(db_err)?;
        if changed > 0 && count_as_auto_send {
            tx.execute(
                "UPDATE pr_feedback_watches \
                 SET auto_sends_used = auto_sends_used + 1, updated_at_ms = ?2 \
                 WHERE thread_uid = ?1",
                params![thread_uid.to_string(), now_ms() as i64],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(changed > 0)
    }

    pub fn pr_feedback_item(
        &self,
        thread_uid: Uuid,
        dedup_key: &str,
    ) -> io::Result<Option<PrFeedbackItem>> {
        self.conn
            .query_row(
                "SELECT thread_uid, dedup_key, kind, source_author, title, body, observed_at_ms, \
                 status, draft_message, delivered_message_uid \
                 FROM pr_feedback_items WHERE thread_uid = ?1 AND dedup_key = ?2",
                params![thread_uid.to_string(), dedup_key],
                row_to_item,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn list_pr_feedback_items(&self, thread_uid: Uuid) -> io::Result<Vec<PrFeedbackItem>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT thread_uid, dedup_key, kind, source_author, title, body, observed_at_ms, \
                 status, draft_message, delivered_message_uid \
                 FROM pr_feedback_items WHERE thread_uid = ?1 \
                 ORDER BY observed_at_ms ASC, dedup_key ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([thread_uid.to_string()], row_to_item)
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }
}
