//! Which commits a client asked for and how each one ended, so a repeated
//! request never commits twice. The message and Git's output are not stored.
use super::{Store, db_err, now_ms};
use rusqlite::{OptionalExtension, params};
use std::io;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS git_commits (
        request_id TEXT PRIMARY KEY, principal TEXT NOT NULL, workspace TEXT NOT NULL,
        digest TEXT NOT NULL, phase TEXT NOT NULL, oid TEXT, created_at_ms INTEGER NOT NULL
    );
";
const KEPT: u32 = 1024;

pub(crate) struct Recorded {
    pub principal: String,
    pub workspace: String,
    pub digest: String,
    /// `running` only describes this daemon's own life. See `lose_git_commits`.
    pub phase: String,
    pub oid: Option<String>,
}

impl Store {
    /// A daemon that stopped during a commit cannot know whether Git finished.
    pub(crate) fn lose_git_commits(&self) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE git_commits SET phase='unknown' WHERE phase='running'",
                [],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    pub(crate) fn git_commit(&self, request: &str) -> io::Result<Option<Recorded>> {
        self.conn
            .query_row(
                "SELECT principal,workspace,digest,phase,oid FROM git_commits WHERE request_id=?1",
                [request],
                |r| {
                    Ok(Recorded {
                        principal: r.get(0)?,
                        workspace: r.get(1)?,
                        digest: r.get(2)?,
                        phase: r.get(3)?,
                        oid: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub(crate) fn begin_git_commit(
        &self,
        request: &str,
        principal: &str,
        workspace: &str,
        digest: &str,
    ) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO git_commits VALUES(?1,?2,?3,?4,'running',NULL,?5)",
            params![request, principal, workspace, digest, now_ms() as i64],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM git_commits WHERE rowid <= last_insert_rowid() - ?1",
            [KEPT],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn end_git_commit(
        &self,
        request: &str,
        phase: &str,
        oid: Option<&str>,
    ) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE git_commits SET phase=?2, oid=?3 WHERE request_id=?1",
                params![request, phase, oid],
            )
            .map(|_| ())
            .map_err(db_err)
    }
}
