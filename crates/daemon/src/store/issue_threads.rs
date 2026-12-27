//! Durable links between conversation threads and external GitHub issues (P73 / #346).
//!
//! Enables showing any existing thread or pull request for an issue before creating another.

use super::{Store, db_err, now_ms};
use rusqlite::params;
use std::io;
use uuid::Uuid;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS thread_issue_links (
        thread_uid    TEXT NOT NULL REFERENCES threads(uid) ON DELETE CASCADE,
        issue_url     TEXT NOT NULL,
        repository    TEXT NOT NULL,
        issue_number  INTEGER NOT NULL CHECK(issue_number > 0),
        role          TEXT NOT NULL,
        worktree_path TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        PRIMARY KEY (thread_uid, issue_url)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS idx_thread_issue_links_url
        ON thread_issue_links(issue_url);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueThreadLink {
    pub thread_uid: Uuid,
    pub issue_url: String,
    pub repository: String,
    pub issue_number: u64,
    pub role: String,
    pub worktree_path: String,
    pub created_at_ms: u64,
}

impl Store {
    pub fn link_thread_issue(
        &self,
        thread_uid: Uuid,
        issue_url: &str,
        repository: &str,
        issue_number: u64,
        role: &str,
        worktree_path: &str,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO thread_issue_links \
                 (thread_uid, issue_url, repository, issue_number, role, worktree_path, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    thread_uid.to_string(),
                    issue_url,
                    repository,
                    issue_number as i64,
                    role,
                    worktree_path,
                    now_ms() as i64
                ],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// Return all threads already linked to `issue_url`, oldest first.
    pub fn existing_threads_for_issue(&self, issue_url: &str) -> io::Result<Vec<IssueThreadLink>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT thread_uid, issue_url, repository, issue_number, role, worktree_path, created_at_ms \
                 FROM thread_issue_links WHERE issue_url = ?1 \
                 ORDER BY created_at_ms ASC, thread_uid ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([issue_url], |r| {
                let uid_raw: String = r.get(0)?;
                let thread_uid = Uuid::parse_str(&uid_raw).map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(io::Error::other("invalid thread_uid")),
                    )
                })?;
                let num: i64 = r.get(3)?;
                let created: i64 = r.get(6)?;
                Ok(IssueThreadLink {
                    thread_uid,
                    issue_url: r.get(1)?,
                    repository: r.get(2)?,
                    issue_number: num.max(0) as u64,
                    role: r.get(4)?,
                    worktree_path: r.get(5)?,
                    created_at_ms: created.max(0) as u64,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Return PR URLs already known locally for `issue_url` (from `pull_links` on branches that
    /// link this issue, or `pr_feedback_watches` attached to threads linked to this issue).
    pub fn existing_prs_for_issue(&self, issue_url: &str) -> io::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT url FROM (
                    SELECT p2.url AS url
                    FROM pull_links p1
                    JOIN pull_links p2
                      ON p1.repository = p2.repository AND p1.branch = p2.branch
                    WHERE p1.url = ?1 AND p2.url LIKE '%/pull/%'
                    UNION
                    SELECT w.pr_url AS url
                    FROM thread_issue_links l
                    JOIN pr_feedback_watches w ON w.thread_uid = l.thread_uid
                    WHERE l.issue_url = ?1
                ) ORDER BY url ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([issue_url], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }
}
