//! Pull request text that was proposed for a branch, and the pull requests and
//! issues linked to it. The branch is named by its repository's Git directory.
use super::{Store, db_err, now_ms};
use crate::git::{Suggestion, link};
use poimen_protocol::v2::pulls::RepoLink;
use rusqlite::{OptionalExtension, params};
use std::io;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS pull_proposals (
        repository BLOB NOT NULL, branch TEXT NOT NULL, title TEXT NOT NULL,
        description TEXT NOT NULL, author TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
        PRIMARY KEY (repository, branch)
    );
    CREATE TABLE IF NOT EXISTS pull_links (
        repository BLOB NOT NULL, branch TEXT NOT NULL, url TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL, PRIMARY KEY (repository, branch, url)
    );
";
const KEPT_PROPOSALS: u32 = 1024;
const MAX_LINKS: usize = 32;

type Key<'a> = (&'a [u8], &'a str);

impl Store {
    pub(crate) fn propose_pull(&self, key: Key, text: &Suggestion) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        // A replaced row gets a new rowid, so rowids keep the order of arrival.
        tx.execute(
            "INSERT OR REPLACE INTO pull_proposals VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                key.0,
                key.1,
                text.title,
                text.description,
                text.by,
                now_ms() as i64
            ],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM pull_proposals WHERE rowid <= last_insert_rowid() - ?1",
            [KEPT_PROPOSALS],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn proposed_pull(&self, key: Key) -> io::Result<Option<Suggestion>> {
        self.conn
            .query_row(
                "SELECT title,description,author FROM pull_proposals
                 WHERE repository=?1 AND branch=?2",
                params![key.0, key.1],
                |r| {
                    Ok(Suggestion {
                        title: r.get(0)?,
                        description: r.get(1)?,
                        by: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub(crate) fn forget_proposal(&self, key: Key) -> io::Result<()> {
        self.conn
            .execute(
                "DELETE FROM pull_proposals WHERE repository=?1 AND branch=?2",
                params![key.0, key.1],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// `false` when the branch already has as many links as it can.
    pub(crate) fn link_pull(&self, key: Key, link: &RepoLink) -> io::Result<bool> {
        let links = self.pull_links(key)?;
        if links.contains(link) {
            return Ok(true);
        }
        if links.len() >= MAX_LINKS {
            return Ok(false);
        }
        self.conn
            .execute(
                "INSERT INTO pull_links VALUES(?1,?2,?3,?4)",
                params![key.0, key.1, link.url, now_ms() as i64],
            )
            .map(|_| true)
            .map_err(db_err)
    }

    pub(crate) fn unlink_pull(&self, key: Key, link: &RepoLink) -> io::Result<()> {
        self.conn
            .execute(
                "DELETE FROM pull_links WHERE repository=?1 AND branch=?2 AND url=?3",
                params![key.0, key.1, link.url],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    pub(crate) fn pull_links(&self, key: Key) -> io::Result<Vec<RepoLink>> {
        let mut query = self
            .conn
            .prepare(
                "SELECT url FROM pull_links WHERE repository=?1 AND branch=?2
                 ORDER BY created_at_ms,url",
            )
            .map_err(db_err)?;
        let urls = query
            .query_map(params![key.0, key.1], |r| r.get::<_, String>(0))
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(db_err)?;
        Ok(urls.iter().filter_map(|url| link(url)).collect())
    }
}
