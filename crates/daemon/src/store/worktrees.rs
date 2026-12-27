//! Durable operator approvals for repository worktree lifecycle scripts (`setup`, `run`,
//! `cleanup`, P70 / #343).
//!
//! Approvals belong to one user on one machine in `state.db` and bind `(repo_root, script_kind)`
//! to the exact SHA-256 fingerprint of the validated script specification and referenced repo files.

use super::{Store, db_err, now_ms};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
use std::io;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS worktree_script_approvals (
        repo_root      TEXT NOT NULL,
        script_kind    TEXT NOT NULL,
        fingerprint    TEXT NOT NULL,
        approved_at_ms INTEGER NOT NULL,
        PRIMARY KEY (repo_root, script_kind)
    ) WITHOUT ROWID;
";

impl Store {
    /// Record or replace operator approval for one worktree script in `repo_root`.
    pub fn approve_worktree_script(
        &self,
        repo_root: &str,
        script_kind: &str,
        fingerprint: &str,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO worktree_script_approvals \
                 (repo_root, script_kind, fingerprint, approved_at_ms) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![repo_root, script_kind, fingerprint, now_ms() as i64],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// Revoke operator approval for one worktree script in `repo_root`.
    pub fn revoke_worktree_script(&self, repo_root: &str, script_kind: &str) -> io::Result<()> {
        self.conn
            .execute(
                "DELETE FROM worktree_script_approvals WHERE repo_root = ?1 AND script_kind = ?2",
                params![repo_root, script_kind],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// Return the approved SHA-256 fingerprint for `(repo_root, script_kind)`, if any.
    pub fn worktree_script_approval(
        &self,
        repo_root: &str,
        script_kind: &str,
    ) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT fingerprint FROM worktree_script_approvals \
                 WHERE repo_root = ?1 AND script_kind = ?2",
                params![repo_root, script_kind],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    /// List all approved fingerprints for `repo_root`, keyed by `script_kind`.
    pub fn list_worktree_script_approvals(
        &self,
        repo_root: &str,
    ) -> io::Result<BTreeMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT script_kind, fingerprint FROM worktree_script_approvals \
                 WHERE repo_root = ?1",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([repo_root], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (kind, fp) = row.map_err(db_err)?;
            out.insert(kind, fp);
        }
        Ok(out)
    }
}
