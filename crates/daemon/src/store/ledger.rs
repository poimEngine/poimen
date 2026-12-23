//! Which commits and publications a client asked for and how each one ended, so
//! a repeated request never runs twice. Their texts and output are not stored.
use super::{Store, db_err, now_ms};
use rusqlite::{OptionalExtension, params};
use std::io;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS git_commits (
        request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, workspace TEXT NOT NULL,
        digest TEXT NOT NULL, phase TEXT NOT NULL, oid TEXT, created_at_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS pull_publications (
        request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, workspace TEXT NOT NULL,
        digest TEXT NOT NULL, phase TEXT NOT NULL, url TEXT, created_at_ms INTEGER NOT NULL
    );
";
const KEPT: u32 = 1024;

#[derive(Clone, Copy)]
pub(crate) enum Ledger {
    Commits,
    Publications,
}
impl Ledger {
    /// The table and the column that holds the result.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Commits => ("git_commits", "oid"),
            Self::Publications => ("pull_publications", "url"),
        }
    }
}

pub(crate) struct Recorded {
    pub principal: String,
    pub workspace: String,
    pub digest: String,
    /// `running` only describes this daemon's own life. See `lose_jobs`.
    pub phase: String,
    /// The commit, or the address of the pull request.
    pub result: Option<String>,
}

impl Store {
    /// A daemon that stopped during a request cannot know whether it finished.
    pub(crate) fn lose_jobs(&self) -> io::Result<()> {
        for ledger in [Ledger::Commits, Ledger::Publications] {
            let (table, _) = ledger.names();
            self.conn
                .execute(
                    &format!("UPDATE {table} SET phase='unknown' WHERE phase='running'"),
                    [],
                )
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub(crate) fn job(&self, ledger: Ledger, request: &str) -> io::Result<Option<Recorded>> {
        let (table, result) = ledger.names();
        self.conn
            .query_row(
                &format!(
                    "SELECT principal,workspace,digest,phase,{result} FROM {table} WHERE request_id=?1"
                ),
                [request],
                |r| {
                    Ok(Recorded {
                        principal: r.get(0)?,
                        workspace: r.get(1)?,
                        digest: r.get(2)?,
                        phase: r.get(3)?,
                        result: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub(crate) fn begin_job(
        &self,
        ledger: Ledger,
        request: &str,
        principal: &str,
        workspace: &str,
        digest: &str,
    ) -> io::Result<()> {
        let (table, _) = ledger.names();
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            &format!("INSERT INTO {table} VALUES(?1,?2,?3,?4,'running',NULL,?5)"),
            params![request, principal, workspace, digest, now_ms() as i64],
        )
        .map_err(db_err)?;
        tx.execute(
            &format!("DELETE FROM {table} WHERE rowid <= last_insert_rowid() - ?1"),
            [KEPT],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn end_job(
        &self,
        ledger: Ledger,
        request: &str,
        phase: &str,
        value: Option<&str>,
    ) -> io::Result<()> {
        let (table, result) = ledger.names();
        self.conn
            .execute(
                &format!("UPDATE {table} SET phase=?2, {result}=?3 WHERE request_id=?1"),
                params![request, phase, value],
            )
            .map(|_| ())
            .map_err(db_err)
    }
}
