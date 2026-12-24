//! SQLite List + Watch on a dedicated, read-only connection.
//! The caller supplies the current authorization on every read.
mod cursor;
pub(crate) use cursor::change_key;

use cursor::Signer;
use poimen_domain::resource::Resource;
use poimen_protocol::{MAX_FRAME_LEN, v2::ENVELOPE_BUDGET, watch::SESSION_KIND};
pub use poimen_sdk::watch::{Change, Error, Frame, Next, Page, Scope, Source};
use rusqlite::{Connection, OpenFlags, params};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PAGE: usize = 100;
const LIFETIME: Duration = Duration::from_secs(30);
const HEARTBEAT: Duration = Duration::from_secs(15);

struct Snapshot {
    incarnation: String,
    mark: u64,
    after: String,
    token: String,
    started: Instant,
}

pub struct Reader {
    db: Connection,
    scope: Scope,
    signer: Signer,
    pending: Option<Snapshot>,
    last_frame: Instant,
    revoked: bool,
}

fn storage(_: rusqlite::Error) -> Error {
    Error::Storage
}

fn head(db: &Connection, origin: &str) -> Result<(String, u64, u64), Error> {
    db.query_row(
        "SELECT incarnation,seq,floor FROM stream_head WHERE origin=?1",
        [origin],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(storage)
}

fn parse(s: &str) -> Result<Resource, Error> {
    serde_json::from_str(s).map_err(|_| Error::InvalidDocument)
}

impl Reader {
    pub(crate) fn open(writer: &Connection, scope: Scope) -> Result<Self, Error> {
        if scope.principal.trim().is_empty()
            || scope.origin.trim().is_empty()
            || scope.workspace.trim().is_empty()
        {
            return Err(Error::Forbidden);
        }
        writer
            .execute(
                "INSERT OR IGNORE INTO stream_head VALUES(?1,lower(hex(randomblob(16))),0,0)",
                [&scope.origin],
            )
            .map_err(storage)?;
        let key: Vec<u8> = writer
            .query_row("SELECT secret FROM watch_key WHERE id=1", [], |r| r.get(0))
            .map_err(storage)?;
        let signer = Signer::new(&key, &scope)?;
        let db = Connection::open_with_flags(
            writer.path().ok_or(Error::Storage)?,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(storage)?;
        db.busy_timeout(crate::store::BUSY_TIMEOUT)
            .map_err(storage)?;
        db.execute_batch(
            "PRAGMA temp_store=FILE;
            CREATE TEMP TABLE snapshot(uid TEXT PRIMARY KEY,document TEXT NOT NULL) WITHOUT ROWID;
            PRAGMA temp.cache_size=-512;",
        )
        .map_err(storage)?;
        Ok(Self {
            db,
            scope,
            signer,
            pending: None,
            last_frame: Instant::now(),
            revoked: false,
        })
    }

    fn authorize(&mut self, current: &Scope) -> Result<(), Error> {
        if self.revoked || current != &self.scope {
            self.revoked = true;
            self.pending = None;
            let _ = self.db.execute("DELETE FROM temp.snapshot", []);
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    // Materialize the selected rows and the high-water mark in the same
    // transaction. No reader holds a WAL snapshot between requests.
    fn freeze(&mut self) -> Result<Snapshot, Error> {
        let tx = self.db.transaction().map_err(storage)?;
        let s = &self.scope;
        let (incarnation, mark, _) = head(&tx, &s.origin)?;
        tx.execute("DELETE FROM temp.snapshot", [])
            .map_err(storage)?;
        tx.execute(
            "INSERT INTO temp.snapshot SELECT uid,document FROM resources
            WHERE owner_machine=?1 AND workspace=?2 AND ifnull(kind=?3, kind<>?6)
            AND (?4 IS NULL OR (json_type(document,'$.spec.target')='text' AND target=?4))
            AND (?5 IS NULL OR phase=?5)
            AND (?7 OR json_extract(spec,'$.poimen_thread') IS NULL)",
            params![
                s.origin,
                s.workspace,
                s.kind,
                s.target,
                s.phase,
                SESSION_KIND,
                s.threads
            ],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
        Ok(Snapshot {
            incarnation,
            mark,
            after: String::new(),
            token: String::new(),
            started: Instant::now(),
        })
    }

    fn page(&self, snap: &mut Snapshot) -> Result<Page, Error> {
        let cursor = self.signer.sign(&snap.incarnation, snap.mark);
        let mut page = Page {
            items: Vec::new(),
            next: Next::Watch(cursor),
        };
        // The serialized Watch token is longer than a continuation. Reserve
        // its envelope before packing rows and count the separating commas.
        let mut bytes = serde_json::to_vec(&page)
            .map_err(|_| Error::InvalidDocument)?
            .len();
        let mut stmt = self
            .db
            .prepare("SELECT uid,document FROM temp.snapshot WHERE uid>?1 ORDER BY uid LIMIT ?2")
            .map_err(storage)?;
        let mut rows = stmt.query(params![snap.after, PAGE + 1]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            let item = parse(&row.get::<_, String>(1).map_err(storage)?)?;
            let size = serde_json::to_vec(&item)
                .map_err(|_| Error::InvalidDocument)?
                .len();
            bytes += size + usize::from(!page.items.is_empty());
            if page.items.len() == PAGE || bytes > MAX_FRAME_LEN - ENVELOPE_BUDGET {
                if page.items.is_empty() {
                    return Err(Error::TooLarge);
                }
                snap.token = Uuid::now_v7().to_string();
                page.next = Next::Continue(snap.token.clone());
                break;
            }
            snap.after = row.get(0).map_err(storage)?;
            page.items.push(item);
        }
        Ok(page)
    }

    fn read(&mut self, cursor: &str) -> Result<Option<Frame>, Error> {
        let tx = self.db.transaction().map_err(storage)?;
        let (incarnation, latest, floor) = head(&tx, &self.scope.origin)?;
        let mut seq = self.signer.verify(&incarnation, cursor)?;
        if seq < floor || seq > latest {
            return Err(Error::CursorExpired);
        }
        if seq == latest {
            return Ok((self.last_frame.elapsed() >= HEARTBEAT).then(|| Frame {
                cursor: cursor.to_owned(),
                change: Change::Heartbeat,
            }));
        }
        let mut stmt = tx
            .prepare(
                "SELECT seq,uid,resource_version,before_doc,after_doc FROM changes
           WHERE origin=?1 AND incarnation=?2 AND seq>?3 ORDER BY seq LIMIT ?4",
            )
            .map_err(storage)?;
        let mut rows = stmt
            .query(params![self.scope.origin, incarnation, seq, PAGE])
            .map_err(storage)?;
        let mut change = Change::Bookmark;
        let start = seq;
        while let Some(row) = rows.next().map_err(storage)? {
            let next: u64 = row.get(0).map_err(storage)?;
            if next != seq + 1 {
                return Err(Error::CursorExpired);
            }
            seq = next;
            let visible = |column: usize| -> Result<Option<Resource>, Error> {
                let doc: Option<String> = row.get(column).map_err(storage)?;
                Ok(doc
                    .as_deref()
                    .map(parse)
                    .transpose()?
                    .filter(|item| self.scope.includes(item)))
            };
            change = match (visible(3)?.is_some(), visible(4)?) {
                (false, None) => continue,
                (false, Some(resource)) => Change::Added { resource },
                (true, Some(resource)) => Change::Modified { resource },
                (true, None) => Change::Deleted {
                    uid: row.get(1).map_err(storage)?,
                    resource_version: row.get(2).map_err(storage)?,
                },
            };
            break;
        }
        if seq == start {
            return Err(Error::CursorExpired);
        }
        let frame = Frame {
            cursor: self.signer.sign(&incarnation, seq),
            change,
        };
        if serde_json::to_vec(&frame)
            .map_err(|_| Error::InvalidDocument)?
            .len()
            > MAX_FRAME_LEN - ENVELOPE_BUDGET
        {
            return Err(Error::TooLarge);
        }
        Ok(Some(frame))
    }
}

impl Source for Reader {
    fn list(&mut self, current: &Scope, continuation: Option<&str>) -> Result<Page, Error> {
        self.authorize(current)?;
        let mut snap = match continuation {
            None => {
                self.pending = None;
                self.freeze()?
            }
            Some(token) => {
                let old = self.pending.take().ok_or(Error::CursorExpired)?;
                let (incarnation, _, floor) = head(&self.db, &current.origin)?;
                if old.started.elapsed() >= LIFETIME
                    || token != old.token
                    || incarnation != old.incarnation
                    || old.mark < floor
                {
                    self.db
                        .execute("DELETE FROM temp.snapshot", [])
                        .map_err(storage)?;
                    return Err(Error::CursorExpired);
                }
                old
            }
        };
        let page = self.page(&mut snap)?;
        if matches!(page.next, Next::Continue(_)) {
            self.pending = Some(snap)
        } else {
            self.db
                .execute("DELETE FROM temp.snapshot", [])
                .map_err(storage)?;
            self.last_frame = Instant::now();
        }
        Ok(page)
    }

    fn watch(&mut self, current: &Scope, cursor: &str) -> Result<Option<Frame>, Error> {
        self.authorize(current)?;
        let frame = self.read(cursor)?;
        if frame.is_some() {
            self.last_frame = Instant::now()
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod peer_tests;
#[cfg(test)]
mod tests;
