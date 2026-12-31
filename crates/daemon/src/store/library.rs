//! The SQLite head, immutable source and file projection intent change atomically.
mod gallery;
pub(super) mod outputs;
use super::{Store, now_ms};
use crate::controllers::patterns::result_hash;
use poimen_protocol::v2::library::{Answer, CHUNK_BYTES, Cursor, Edit, Entry, Format, MAX_PAGE};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use uuid::Uuid;

pub(crate) type Result<T> = std::result::Result<T, &'static str>;

fn db<T>(r: rusqlite::Result<T>) -> Result<T> {
    r.map_err(|_| "storage_error")
}
fn uuid_at(r: &Row<'_>, i: usize) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&r.get::<_, String>(i)?).map_err(|_| rusqlite::Error::InvalidQuery)
}
const COLUMNS: &str =
    "r.id,r.rev,r.parent,r.name,r.format,r.digest,r.length,r.deleted,r.seq,r.tags";
fn row(r: &Row<'_>) -> rusqlite::Result<Entry> {
    let parent: Option<String> = r.get(2)?;
    Ok(Entry {
        id: uuid_at(r, 0)?,
        revision: uuid_at(r, 1)?,
        parent: parent
            .map(|s| Uuid::parse_str(&s))
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        name: r.get(3)?,
        format: match r.get::<_, String>(4)?.as_str() {
            "toml" => Format::Toml,
            "json" => Format::Json,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        digest: r.get(5)?,
        length: r.get(6)?,
        deleted: r.get(7)?,
        sequence: r.get(8)?,
        tags: serde_json::from_str(&r.get::<_, String>(9)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}
pub(super) fn find(c: &Connection, scope: &str, id: Uuid, rev: Option<Uuid>) -> Result<Entry> {
    let sql = format!(
        "SELECT {COLUMNS} FROM flow_revisions r WHERE scope=? AND id=? AND (?3 IS NULL OR rev=?3) ORDER BY seq DESC LIMIT 1"
    );
    db(c.query_row(
        &sql,
        params![scope, id.to_string(), rev.map(|v| v.to_string())],
        row,
    )
    .optional())?
    .ok_or("not_found")
}
fn current(c: &Connection, scope: &str, id: Uuid, base: Uuid) -> Result<Entry> {
    let head = find(c, scope, id, None)?;
    if head.revision != base {
        return Err("conflict");
    }
    Ok(head)
}
pub(crate) fn valid_edit(edit: &Edit) -> Result<()> {
    if edit.id.is_some() != edit.base.is_some()
        || edit.tags.len() > 8
        || edit
            .tags
            .iter()
            .any(|t| poimen_config::validate_slug(t).is_err())
    {
        return Err("invalid_request");
    }
    poimen_config::validate_slug(&edit.name).map_err(|_| "invalid_request")
}
pub(crate) const BUNDLED_SCOPE: &str = "bundled";

fn projection(
    tx: &Transaction<'_>,
    scope: &str,
    entry: &Entry,
    prior: Option<&str>,
    target: Option<&str>,
) -> Result<()> {
    if scope == BUNDLED_SCOPE {
        return Ok(());
    }
    db(tx.execute(
        "INSERT INTO flow_projections(scope,name,format,prior,target) VALUES (?,?,?,?,?)
        ON CONFLICT(scope,name,format) DO UPDATE SET target=excluded.target",
        params![scope, &entry.name, entry.format.extension(), prior, target],
    ))?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct Details {
    pub(super) schema: u32,
    pub(super) roles: String,
}

pub(super) fn append(
    tx: &Transaction<'_>,
    scope: &str,
    previous: Option<&Entry>,
    entry: &mut Entry,
    revision: Uuid,
    details: &Details,
) -> Result<()> {
    if db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM flow_heads WHERE scope=? AND name=? AND id<>? AND deleted=0)",
        params![scope, entry.name, entry.id.to_string()],
        |r| r.get::<_, bool>(0),
    ))? && !entry.deleted
    {
        return Err("name_conflict");
    }
    entry.parent = previous.map(|e| e.revision);
    entry.revision = revision;
    db(tx.execute("INSERT INTO flow_revisions(scope,id,rev,parent,name,format,digest,length,deleted,tags,roles,schema_version,created_ms)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",params![scope,entry.id.to_string(),entry.revision.to_string(),entry.parent.map(|v|v.to_string()),entry.name,entry.format.extension(),entry.digest,entry.length,entry.deleted,serde_json::to_string(&entry.tags).map_err(|_|"internal")?,details.roles,details.schema,now_ms()]))?;
    entry.sequence = tx.last_insert_rowid() as u64;
    db(tx.execute("INSERT INTO flow_heads VALUES(?,?,?,?,?) ON CONFLICT(scope,id) DO UPDATE SET rev=excluded.rev,name=excluded.name,deleted=excluded.deleted",
        params![scope,entry.id.to_string(),entry.revision.to_string(),entry.name,entry.deleted]))?;
    let old = previous.filter(|p| !p.deleted);
    let same = old.filter(|p| p.name == entry.name && p.format == entry.format);
    if let Some(prior) = old.filter(|_| same.is_none() || entry.deleted) {
        projection(tx, scope, prior, Some(&prior.digest), None)?;
    }
    if !entry.deleted {
        projection(
            tx,
            scope,
            entry,
            same.map(|p| p.digest.as_str()),
            Some(&entry.digest),
        )?;
    }
    Ok(())
}

pub(crate) enum Change {
    Rename(String),
    Duplicate(String),
    Delete,
    Restore(Uuid),
}
impl Store {
    pub(crate) fn library_save(&mut self, scope: &str, edit: &Edit, source: &str) -> Result<Entry> {
        valid_edit(edit)?;
        let flow = match edit.format {
            Format::Toml => poimen_config::patterns::parse_toml(source),
            Format::Json => poimen_config::patterns::parse_json(source.as_bytes()),
        }
        .map_err(|_| "invalid_graph")?;
        let details = Details {
            schema: flow.version,
            roles: flow
                .nodes
                .iter()
                .map(|n| n.role.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        };
        let tx = db(self.conn.transaction())?;
        let previous = edit
            .id
            .zip(edit.base)
            .map(|(id, base)| current(&tx, scope, id, base))
            .transpose()?;
        if previous.as_ref().is_some_and(|e| e.deleted) {
            return Err("conflict");
        }
        let digest = result_hash(source);
        let mut entry = Entry {
            id: edit.id.unwrap_or_else(Uuid::now_v7),
            revision: Uuid::nil(),
            parent: None,
            name: edit.name.clone(),
            format: edit.format,
            digest,
            length: source.len() as u32,
            deleted: false,
            sequence: 0,
            tags: edit.tags.clone(),
        };
        if let Some(head) = previous.as_ref().filter(|p| {
            p.digest == entry.digest
                && p.name == entry.name
                && p.format == entry.format
                && p.tags == entry.tags
        }) {
            return Ok(head.clone());
        }
        let used_here: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM flow_revisions WHERE scope=? AND digest=?)",
            params![scope, entry.digest],
            |r| r.get(0),
        ))?;
        if !used_here
            && charged(&tx, scope)?.saturating_add(u64::from(entry.length)) > limits(&tx, scope)?.1
        {
            return Err("quota_exceeded");
        }
        db(tx.execute(
            "INSERT OR IGNORE INTO flow_sources VALUES(?,?,?)",
            params![entry.digest, source, entry.length],
        ))?;
        gallery::index_source(&tx, &entry.digest, entry.format, &flow)?;
        append(
            &tx,
            scope,
            previous.as_ref(),
            &mut entry,
            Uuid::now_v7(),
            &details,
        )?;
        db(tx.commit())?;
        Ok(entry)
    }
    pub(crate) fn library_change(
        &mut self,
        scope: &str,
        id: Uuid,
        base: Uuid,
        change: Change,
    ) -> Result<Entry> {
        let tx = db(self.conn.transaction())?;
        let duplicate = matches!(change, Change::Duplicate(_));
        let head = if duplicate {
            find(&tx, scope, id, Some(base))?
        } else {
            current(&tx, scope, id, base)?
        };
        let mut entry = head.clone();
        match change {
            Change::Rename(name) | Change::Duplicate(name) => {
                if entry.deleted {
                    return Err("conflict");
                }
                poimen_config::validate_slug(&name).map_err(|_| "invalid_request")?;
                entry.name = name;
                if duplicate {
                    entry.id = Uuid::now_v7();
                }
            }
            Change::Delete => {
                if entry.deleted {
                    return Err("conflict");
                }
                entry.deleted = true;
            }
            Change::Restore(rev) => {
                entry = find(&tx, scope, id, Some(rev))?;
                entry.deleted = false;
            }
        }
        let details = db(tx.query_row(
            "SELECT schema_version,roles FROM flow_revisions WHERE rev=?",
            [entry.revision.to_string()],
            |r| {
                Ok(Details {
                    schema: r.get(0)?,
                    roles: r.get(1)?,
                })
            },
        ))?;
        append(
            &tx,
            scope,
            (!duplicate).then_some(&head),
            &mut entry,
            Uuid::now_v7(),
            &details,
        )?;
        db(tx.commit())?;
        Ok(entry)
    }
    pub(crate) fn library_open(
        &self,
        scope: &str,
        id: Uuid,
        revision: Option<Uuid>,
        offset: u32,
    ) -> Result<Answer> {
        let entry = find(&self.conn, scope, id, revision)?;
        if revision.is_none() && entry.deleted {
            return Err("not_found");
        }
        if offset > entry.length {
            return Err("invalid_request");
        }
        let mut bytes: Vec<u8> = db(self.conn.query_row(
            "SELECT substr(CAST(source AS BLOB),?,?) FROM flow_sources WHERE digest=?",
            params![u64::from(offset) + 1, CHUNK_BYTES, entry.digest],
            |r| r.get(0),
        ))?;
        if let Err(error) = std::str::from_utf8(&bytes) {
            if error.error_len().is_some() || error.valid_up_to() == 0 {
                return Err("invalid_request");
            }
            bytes.truncate(error.valid_up_to());
        }
        let end = offset + bytes.len() as u32;
        let next = (end < entry.length).then_some(end);
        Ok(Answer::Content {
            entry,
            offset,
            text: String::from_utf8(bytes).map_err(|_| "internal")?,
            next,
        })
    }
    pub(crate) fn library_page(
        &self,
        scope: &str,
        query: &str,
        cursor: Option<Cursor>,
        limit: u8,
        deleted: bool,
    ) -> Result<Answer> {
        if query.len() > 256 {
            return Err("invalid_request");
        }
        let limit = page_size(limit)?;
        let latest = self.library_latest(scope)?;
        let snapshot = cursor.as_ref().map_or(latest, |c| c.snapshot);
        self.library_cursor(scope, snapshot, latest)?;
        let after = cursor.map_or_else(String::new, |c| c.after.to_string());
        let sql = format!(
            "SELECT {COLUMNS} FROM flow_revisions r WHERE scope=?1 AND id>?2 AND seq=(SELECT MAX(s.seq) FROM flow_revisions s WHERE s.scope=r.scope AND s.id=r.id AND s.seq<=?3) AND (r.deleted=0 OR ?4) AND instr(lower(r.name||' '||r.roles||' '||r.tags),lower(?5))>0 ORDER BY r.id LIMIT ?6"
        );
        let mut stmt = db(self.conn.prepare(&sql))?;
        let mut entries = db(db(stmt.query_map(
            params![scope, after, snapshot, deleted, query, limit + 1],
            row,
        ))?
        .collect::<rusqlite::Result<Vec<_>>>())?;
        let more = entries.len() > limit;
        entries.truncate(limit);
        Ok(Answer::Page {
            next: if more {
                entries.last().map(|e| Cursor {
                    snapshot,
                    after: e.id,
                })
            } else {
                None
            },
            entries,
            snapshot,
        })
    }
    fn library_latest(&self, scope: &str) -> Result<u64> {
        db(self.conn.query_row("SELECT max(coalesce((SELECT max(seq) FROM flow_revisions WHERE scope=?1),0),coalesce((SELECT floor FROM flow_watermarks WHERE scope=?1),0))",[scope],|r|r.get(0)))
    }
    fn library_cursor(&self, scope: &str, cursor: u64, latest: u64) -> Result<()> {
        let floor = db(self
            .conn
            .query_row(
                "SELECT floor FROM flow_watermarks WHERE scope=?",
                [scope],
                |r| r.get::<_, u64>(0),
            )
            .optional())?
        .unwrap_or(0);
        if cursor < floor || cursor > latest {
            Err("cursor_expired")
        } else {
            Ok(())
        }
    }
    pub(crate) fn library_changes(&self, scope: &str, after: u64, limit: u8) -> Result<Answer> {
        let limit = page_size(limit)?;
        self.library_cursor(scope, after, self.library_latest(scope)?)?;
        let sql = format!(
            "SELECT {COLUMNS} FROM flow_revisions r WHERE scope=? AND seq>? ORDER BY seq LIMIT ?"
        );
        let mut stmt = db(self.conn.prepare(&sql))?;
        let mut entries = db(db(stmt.query_map(params![scope, after, limit + 1], row))?
            .collect::<rusqlite::Result<Vec<_>>>())?;
        let more = entries.len() > limit;
        entries.truncate(limit);
        Ok(Answer::Changes {
            cursor: entries.last().map_or(after, |e| e.sequence),
            entries,
            more,
        })
    }
}
fn page_size(limit: u8) -> Result<usize> {
    let limit = usize::from(limit);
    if (1..=MAX_PAGE).contains(&limit) {
        Ok(limit)
    } else {
        Err("invalid_request")
    }
}

impl Store {
    pub(crate) fn library_named(&self, scope: &str, name: &str) -> Result<Option<Entry>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM flow_heads h JOIN flow_revisions r ON r.rev=h.rev WHERE h.scope=? AND h.name=? AND h.deleted=0"
        );
        db(self
            .conn
            .query_row(&sql, params![scope, name], row)
            .optional())
    }
    pub(crate) fn library_revision_name(
        &self,
        scope: &str,
        id: Uuid,
        revision: Uuid,
    ) -> Result<String> {
        Ok(find(&self.conn, scope, id, Some(revision))?.name)
    }

    pub(crate) fn library_bundled(&mut self) -> Result<()> {
        use std::sync::OnceLock;
        type Catalog = (String, Vec<(&'static str, String)>);
        static CATALOG: OnceLock<Catalog> = OnceLock::new();
        if CATALOG.get().is_none() {
            let mut sources = Vec::new();
            let mut index = String::new();
            for (&name, flow) in poimen_config::builtin_typed_templates() {
                let source =
                    poimen_config::patterns::preview_toml(flow).map_err(|_| "invalid_graph")?;
                index.push_str(name);
                index.push(':');
                index.push_str(&result_hash(&source));
                index.push('\n');
                sources.push((name, source));
            }
            let _ = CATALOG.set((result_hash(&index), sources));
        }
        let (digest, sources) = CATALOG.get().ok_or("internal")?;
        let installed: bool = db(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM flow_bundled_catalog WHERE digest=?)",
            [digest],
            |r| r.get(0),
        ))?;
        if installed {
            return Ok(());
        }
        for (name, source) in sources {
            self.import_file(BUNDLED_SCOPE, name, Format::Toml, source)?;
        }
        let entries = {
            let mut q = db(self
                .conn
                .prepare("SELECT id,rev,name FROM flow_heads WHERE scope=? AND deleted=0"))?;
            db(db(q.query_map([BUNDLED_SCOPE], |r| {
                Ok((uuid_at(r, 0)?, uuid_at(r, 1)?, r.get::<_, String>(2)?))
            }))?
            .collect::<rusqlite::Result<Vec<_>>>())?
        };
        for (id, revision, name) in entries {
            if !poimen_config::builtin_typed_templates().contains_key(name.as_str()) {
                self.library_change(BUNDLED_SCOPE, id, revision, Change::Delete)?;
            }
        }
        db(self.conn.execute("INSERT INTO flow_bundled_catalog(singleton,digest) VALUES (1,?) ON CONFLICT(singleton) DO UPDATE SET digest=excluded.digest",[digest]))?;
        Ok(())
    }

    pub(crate) fn library_check_files(
        &mut self,
        scope: &str,
        dir: &std::path::Path,
        id: Option<Uuid>,
        destination: Option<&str>,
    ) -> Result<()> {
        let head = id.map(|id| find(&self.conn, scope, id, None)).transpose()?;
        let mut names = std::collections::BTreeSet::new();
        if let Some(head) = &head {
            names.insert(head.name.as_str());
        }
        if let Some(name) = destination {
            names.insert(name);
        }
        for name in names {
            poimen_config::validate_slug(name).map_err(|_| "invalid_request")?;
            let mut files = Vec::new();
            for format in [Format::Toml, Format::Json] {
                let path = dir.join(format!("{name}.{}", format.extension()));
                match poimen_config::patterns::read_library_source(&path) {
                    Ok(source) => files.push((format, source)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err("projection_error"),
                }
            }
            if files.len() > 1 {
                return Err("name_conflict");
            }
            if let Some((format, source)) = files.pop() {
                self.import_file(scope, name, format, &source)?;
            } else if let Some(entry) = self.library_named(scope, name)? {
                self.library_change(scope, entry.id, entry.revision, Change::Delete)?;
            }
        }
        self.library_flush(scope, dir, false)
    }
    fn import_file(&mut self, scope: &str, name: &str, format: Format, source: &str) -> Result<()> {
        let head = self.library_named(scope, name)?;
        if head.is_none()
            && super::library_mesh::retired_file(
                &self.conn,
                scope,
                name,
                format.extension(),
                &result_hash(source),
            )
            .map_err(|_| "storage_error")?
        {
            return Ok(());
        }
        if head.as_ref().is_some_and(|e| e.format != format) {
            return Err("name_conflict");
        }
        if head
            .as_ref()
            .is_some_and(|e| e.digest == result_hash(source))
        {
            return Ok(());
        }
        self.library_save(
            scope,
            &Edit {
                id: head.as_ref().map(|e| e.id),
                base: head.as_ref().map(|e| e.revision),
                name: name.into(),
                format,
                tags: head.map(|e| e.tags).unwrap_or_default(),
            },
            source,
        )?;
        Ok(())
    }
    pub(crate) fn library_flush(
        &mut self,
        scope: &str,
        dir: &std::path::Path,
        reconcile: bool,
    ) -> Result<()> {
        use std::io::ErrorKind;
        loop {
            let record=db(self.conn.query_row("SELECT name,format,prior,target FROM flow_projections WHERE scope=? ORDER BY name LIMIT 1",[scope],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?))).optional())?;
            let Some((name, ext, prior, target)) = record else {
                return Ok(());
            };
            poimen_config::validate_slug(&name).map_err(|_| "storage_error")?;
            let format = match ext.as_str() {
                "toml" => Format::Toml,
                "json" => Format::Json,
                _ => return Err("storage_error"),
            };
            let path = dir.join(format!("{name}.{ext}"));
            let disk = match poimen_config::patterns::read_library_source(&path) {
                Ok(s) => Some(s),
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(_) => return Err("projection_error"),
            };
            let seen = disk.as_deref().map(result_hash);
            if seen != target {
                if seen != prior {
                    if !reconcile {
                        return Err("projection_conflict");
                    }
                    if let Some(text) = disk {
                        self.import_file(scope, &name, format, &text)?;
                    } else if let Some(head) = self.library_named(scope, &name)? {
                        self.library_change(scope, head.id, head.revision, Change::Delete)?;
                    }
                } else if let Some(digest) = target.as_ref() {
                    let source: String = db(self.conn.query_row(
                        "SELECT source FROM flow_sources WHERE digest=?",
                        [digest],
                        |r| r.get(0),
                    ))?;
                    poimen_config::patterns::write_library_source(&path, &source, seen.is_some())
                        .map_err(|_| "projection_error")?;
                } else {
                    std::fs::remove_file(&path).map_err(|_| "projection_error")?;
                    std::fs::File::open(dir)
                        .and_then(|d| d.sync_all())
                        .map_err(|_| "projection_error")?;
                }
            }
            db(self.conn.execute(
                "DELETE FROM flow_projections WHERE scope=? AND name=? AND format=?",
                params![scope, name, ext],
            ))?;
        }
    }
    pub(crate) fn library_discover(&mut self, scope: &str, dir: &std::path::Path) -> Result<()> {
        let initialized: bool = db(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM flow_discovery WHERE scope=?)",
            [scope],
            |r| r.get(0),
        ))?;
        if !initialized {
            self.library_refresh(scope, dir)?;
        } else {
            self.library_flush(scope, dir, false)?;
        }
        Ok(())
    }
    pub(crate) fn library_refresh(&mut self, scope: &str, dir: &std::path::Path) -> Result<usize> {
        self.library_flush(scope, dir, true)?;
        let mut seen = std::collections::BTreeSet::new();
        if poimen_config::patterns::check_library_dir(dir).map_err(|_| "projection_error")? {
            for (position, item) in std::fs::read_dir(dir)
                .map_err(|_| "projection_error")?
                .enumerate()
            {
                if position >= 10000 {
                    return Err("resource_capacity");
                }
                let path = item.map_err(|_| "projection_error")?.path();
                let format = match path.extension().and_then(|x| x.to_str()) {
                    Some("toml") => Format::Toml,
                    Some("json") => Format::Json,
                    _ => continue,
                };
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or("invalid_request")?;
                poimen_config::validate_slug(name).map_err(|_| "invalid_request")?;
                if !seen.insert(name.to_owned()) {
                    return Err("name_conflict");
                }
                if seen.len() > 10000 {
                    return Err("resource_capacity");
                }
                let text = poimen_config::patterns::read_library_source(&path)
                    .map_err(|_| "projection_error")?;
                self.import_file(scope, name, format, &text)?;
            }
        }
        let heads = {
            let mut stmt = db(self
                .conn
                .prepare("SELECT id,rev,name FROM flow_heads WHERE scope=? AND deleted=0"))?;
            db(db(stmt.query_map([scope], |r| {
                Ok((uuid_at(r, 0)?, uuid_at(r, 1)?, r.get::<_, String>(2)?))
            }))?
            .collect::<rusqlite::Result<Vec<_>>>())?
        };
        for (id, rev, name) in heads {
            if !seen.contains(&name) {
                self.library_change(scope, id, rev, Change::Delete)?;
            }
        }
        self.library_flush(scope, dir, true)?;
        db(self
            .conn
            .execute("INSERT OR IGNORE INTO flow_discovery VALUES(?)", [scope]))?;
        Ok(seen.len())
    }
}

fn limits(c: &Connection, scope: &str) -> Result<(u32, u64)> {
    Ok(db(c
        .query_row(
            "SELECT history_days,max_bytes FROM flow_limits WHERE scope=?",
            [scope],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?
    .unwrap_or_else(|| {
        let f = poimen_config::FlowLimits::default();
        (f.retention_days, f.artifact_quota_bytes)
    }))
}
pub(super) fn charged(c: &Connection, scope: &str) -> Result<u64> {
    db(c.query_row("SELECT (SELECT coalesce(sum(length),0) FROM flow_sources WHERE digest IN (SELECT digest FROM flow_revisions WHERE scope=?1 UNION SELECT b.digest FROM library_mesh_blobs b WHERE b.scope=coalesce((SELECT scope FROM library_mesh_bindings WHERE local_scope=?1),CASE WHEN ?1='user' THEN 'user' END))) + (SELECT coalesce(sum(length),0) FROM flow_output_blobs WHERE scope=?1) + (SELECT coalesce(sum(reserved),0) FROM library_mesh_pending WHERE scope=coalesce((SELECT scope FROM library_mesh_bindings WHERE local_scope=?1),CASE WHEN ?1='user' THEN 'user' END))",[scope],|r|r.get(0)))
}
impl Store {
    pub(crate) fn library_configure(
        &self,
        scope: &str,
        config: poimen_config::FlowLimits,
    ) -> Result<()> {
        db(self.conn.execute("INSERT INTO flow_limits SELECT ?1,min(?2,coalesce((SELECT history_days FROM flow_limit_overrides WHERE scope=?1),?2)),min(?3,coalesce((SELECT max_bytes FROM flow_limit_overrides WHERE scope=?1),?3)) ON CONFLICT(scope) DO UPDATE SET history_days=excluded.history_days,max_bytes=excluded.max_bytes WHERE history_days<>excluded.history_days OR max_bytes<>excluded.max_bytes",params![scope,config.retention_days,config.artifact_quota_bytes]))?;
        Ok(())
    }
    pub(crate) fn library_limits(&self, scope: &str, days: u32, bytes: u64) -> Result<()> {
        if !(1..=3650).contains(&days) || !(1024..=(1_u64 << 40)).contains(&bytes) {
            return Err("invalid_request");
        }
        db(self.conn.execute("INSERT INTO flow_limit_overrides VALUES(?,?,?) ON CONFLICT(scope) DO UPDATE SET history_days=excluded.history_days,max_bytes=excluded.max_bytes",params![scope,days,bytes]))?;
        Ok(())
    }
    pub(crate) fn library_storage(&mut self, scope: &str, collect: bool) -> Result<Answer> {
        if collect {
            super::library_mesh::before_collection(&self.conn, scope).map_err(|e| match e {
                super::library_mesh::Error::Quota => "quota_exceeded",
                _ => "storage_error",
            })?;
        }
        let tx = db(self.conn.transaction())?;
        let (days, _) = limits(&tx, scope)?;
        let now = now_ms();
        let cutoff = now.saturating_sub(u64::from(days) * 86_400_000);
        let occupied_bytes = charged(&tx, scope)?;
        // Keep all history for an eligible peer with an outstanding acknowledgment.
        // Each pinned revision and the current, live head survive a collection.
        db(tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS flow_garbage(rev TEXT PRIMARY KEY);DELETE FROM flow_garbage;"))?;
        db(tx.execute("INSERT INTO flow_garbage SELECT r.rev FROM flow_revisions r WHERE r.scope=?1 AND r.created_ms<=?2
            AND NOT EXISTS(SELECT 1 FROM flow_pins p WHERE p.revision=r.rev)
            AND NOT EXISTS(SELECT 1 FROM flow_heads h WHERE h.scope=r.scope AND h.id=r.id AND (h.rev=r.rev AND h.deleted=0 OR h.deleted=1 AND EXISTS(SELECT 1 FROM flow_pins p JOIN flow_revisions s ON s.rev=p.revision WHERE s.id=h.id AND s.scope=h.scope)))
            AND NOT EXISTS(SELECT 1 FROM flow_projections x WHERE x.scope=r.scope AND (x.target=r.digest OR x.prior=r.digest))
            AND NOT EXISTS(SELECT 1 FROM flow_peer_cursors pc WHERE pc.scope=?1 AND pc.expires_ms>?3 AND pc.acknowledged<(SELECT MAX(seq) FROM flow_revisions WHERE scope=?1))",params![scope,cutoff,now]))?;
        let reclaimable_bytes:u64=db(tx.query_row("SELECT coalesce(sum(length),0) FROM flow_sources WHERE digest IN (
                SELECT digest FROM flow_revisions WHERE rev IN flow_garbage)
            AND NOT EXISTS(SELECT 1 FROM flow_revisions retained WHERE retained.digest=flow_sources.digest AND retained.rev NOT IN flow_garbage)
            AND NOT EXISTS(SELECT 1 FROM flow_source_owners o WHERE o.digest=flow_sources.digest) AND NOT EXISTS(SELECT 1 FROM flow_projections p WHERE p.target=flow_sources.digest)",[],|r|r.get(0)))?;
        let reclaimable_bytes = reclaimable_bytes + outputs::collect(&tx, scope, cutoff, collect)?;
        let removed: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM flow_garbage)",
            [],
            |r| r.get(0),
        ))?;
        if collect && removed {
            db(tx.execute("INSERT INTO flow_watermarks SELECT ?1,MAX(seq) FROM flow_revisions WHERE scope=?1 ON CONFLICT(scope) DO UPDATE SET floor=max(floor,excluded.floor)",[scope]))?;
            db(tx.execute("DELETE FROM flow_heads WHERE rev IN flow_garbage", []))?;
            db(tx.execute("DELETE FROM flow_revisions WHERE rev IN flow_garbage", []))?;
            db(tx.execute("DELETE FROM flow_sources WHERE NOT EXISTS(SELECT 1 FROM flow_revisions WHERE digest=flow_sources.digest) AND NOT EXISTS(SELECT 1 FROM flow_source_owners o WHERE o.digest=flow_sources.digest) AND NOT EXISTS(SELECT 1 FROM flow_projections WHERE target=flow_sources.digest)",[]))?;
        }
        let oldest_cursor = db(tx
            .query_row(
                "SELECT floor FROM flow_watermarks WHERE scope=?",
                [scope],
                |r| r.get(0),
            )
            .optional())?
        .unwrap_or(0);
        db(tx.commit())?;
        Ok(Answer::Storage {
            occupied_bytes,
            reclaimable_bytes,
            reclaimed_bytes: if collect { reclaimable_bytes } else { 0 },
            oldest_cursor,
        })
    }
}
impl Store {
    pub(crate) fn library_flow(
        &self,
        scope: &str,
        id: Uuid,
        revision: Uuid,
    ) -> Result<poimen_domain::flow::Flow> {
        let entry = find(&self.conn, scope, id, Some(revision))?;
        if entry.deleted {
            return Err("not_found");
        }
        let source: String = db(self.conn.query_row(
            "SELECT source FROM flow_sources WHERE digest=?",
            [&entry.digest],
            |r| r.get(0),
        ))?;
        if result_hash(&source) != entry.digest {
            return Err("storage_error");
        }
        match entry.format {
            Format::Toml => poimen_config::patterns::parse_toml(&source),
            Format::Json => poimen_config::patterns::parse_json(source.as_bytes()),
        }
        .map_err(|_| "invalid_graph")
    }
}

#[cfg(test)]
mod tests;
